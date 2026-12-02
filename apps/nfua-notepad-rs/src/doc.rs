//! Text document buffer, cursor & selection model, multi-level undo/redo with typing
//! coalescing, word boundaries, find/replace, atomic file I/O, and Super User Mode syntax tokens.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl Pos {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eol {
    Lf,
    CrLf,
    Cr,
}

impl Eol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::CrLf => "CRLF",
            Self::Cr => "CR",
        }
    }

    pub fn key_name(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::CrLf => "crlf",
            Self::Cr => "cr",
        }
    }

    pub fn from_setting(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lf" | "unix" | "\n" => Some(Self::Lf),
            "crlf" | "dos" | "\r\n" => Some(Self::CrLf),
            "cr" | "mac" | "macintosh" | "\r" => Some(Self::Cr),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Utf16LeNoBom,
    Utf16BeNoBom,
    Utf32Le,
    Utf32Be,
    Utf32LeNoBom,
    Utf32BeNoBom,
    Cp1251,
    Koi8U,
    Koi8R,
    Cp866,
    Cp1125,
    Iso8859_5,
    Cp1252,
    Cp1250,
    Latin1,
}

impl Encoding {
    #[allow(dead_code)]
    pub const ALL: &'static [Encoding] = &[
        Self::Utf8,
        Self::Utf8Bom,
        Self::Utf16Le,
        Self::Utf16Be,
        Self::Utf16LeNoBom,
        Self::Utf16BeNoBom,
        Self::Utf32Le,
        Self::Utf32Be,
        Self::Utf32LeNoBom,
        Self::Utf32BeNoBom,
        Self::Cp1251,
        Self::Koi8U,
        Self::Koi8R,
        Self::Cp866,
        Self::Cp1125,
        Self::Iso8859_5,
        Self::Cp1252,
        Self::Cp1250,
        Self::Latin1,
    ];

    pub const PRIMARY: &'static [Encoding] = &[
        Self::Utf8,
        Self::Utf8Bom,
        Self::Utf16Le,
        Self::Utf16Be,
        Self::Cp1251,
        Self::Koi8U,
        Self::Koi8R,
        Self::Cp866,
        Self::Cp1252,
    ];

    pub const MORE: &'static [Encoding] = &[
        Self::Utf16LeNoBom,
        Self::Utf16BeNoBom,
        Self::Utf32Le,
        Self::Utf32Be,
        Self::Utf32LeNoBom,
        Self::Utf32BeNoBom,
        Self::Cp1125,
        Self::Iso8859_5,
        Self::Cp1250,
        Self::Latin1,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf8Bom => "utf-8-bom",
            Self::Utf16Le => "utf-16-le",
            Self::Utf16Be => "utf-16-be",
            Self::Utf16LeNoBom => "utf-16-le-nobom",
            Self::Utf16BeNoBom => "utf-16-be-nobom",
            Self::Utf32Le => "utf-32-le",
            Self::Utf32Be => "utf-32-be",
            Self::Utf32LeNoBom => "utf-32-le-nobom",
            Self::Utf32BeNoBom => "utf-32-be-nobom",
            Self::Cp1251 => "cp1251",
            Self::Koi8U => "koi8-u",
            Self::Koi8R => "koi8-r",
            Self::Cp866 => "cp866",
            Self::Cp1125 => "cp1125",
            Self::Iso8859_5 => "iso-8859-5",
            Self::Cp1252 => "cp1252",
            Self::Cp1250 => "cp1250",
            Self::Latin1 => "latin-1",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Some(Self::Utf8),
            "utf-8-bom" | "utf8_bom" | "utf8-bom" => Some(Self::Utf8Bom),
            "utf-16-le" | "utf16le" | "utf16-le" => Some(Self::Utf16Le),
            "utf-16-be" | "utf16be" | "utf16-be" => Some(Self::Utf16Be),
            "utf-16-le-nobom" | "utf16le-nobom" => Some(Self::Utf16LeNoBom),
            "utf-16-be-nobom" | "utf16be-nobom" => Some(Self::Utf16BeNoBom),
            "utf-32-le" | "utf32le" | "utf32-le" => Some(Self::Utf32Le),
            "utf-32-be" | "utf32be" | "utf32-be" => Some(Self::Utf32Be),
            "utf-32-le-nobom" | "utf32le-nobom" => Some(Self::Utf32LeNoBom),
            "utf-32-be-nobom" | "utf32be-nobom" => Some(Self::Utf32BeNoBom),
            "cp1251" | "1251" => Some(Self::Cp1251),
            "koi8-u" | "koi8_u" | "koi8u" => Some(Self::Koi8U),
            "koi8-r" | "koi8_r" | "koi8r" => Some(Self::Koi8R),
            "cp866" | "866" => Some(Self::Cp866),
            "cp1125" | "1125" => Some(Self::Cp1125),
            "iso-8859-5" | "iso8859-5" | "iso8859_5" => Some(Self::Iso8859_5),
            "cp1252" | "1252" => Some(Self::Cp1252),
            "cp1250" | "1250" => Some(Self::Cp1250),
            "latin-1" | "latin1" | "iso-8859-1" => Some(Self::Latin1),
            _ => None,
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 with BOM",
            Self::Utf16Le | Self::Utf16LeNoBom => "UTF-16 LE",
            Self::Utf16Be | Self::Utf16BeNoBom => "UTF-16 BE",
            Self::Utf32Le | Self::Utf32LeNoBom => "UTF-32 LE",
            Self::Utf32Be | Self::Utf32BeNoBom => "UTF-32 BE",
            Self::Cp1251 => "CP1251",
            Self::Koi8U => "KOI8-U",
            Self::Koi8R => "KOI8-R",
            Self::Cp866 => "CP866",
            Self::Cp1125 => "CP1125",
            Self::Iso8859_5 => "ISO-8859-5",
            Self::Cp1252 => "CP1252",
            Self::Cp1250 => "CP1250",
            Self::Latin1 => "ISO-8859-1",
        }
    }

    pub fn menu_label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 with BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Utf16LeNoBom => "UTF-16 LE (no BOM)",
            Self::Utf16BeNoBom => "UTF-16 BE (no BOM)",
            Self::Utf32Le => "UTF-32 LE",
            Self::Utf32Be => "UTF-32 BE",
            Self::Utf32LeNoBom => "UTF-32 LE (no BOM)",
            Self::Utf32BeNoBom => "UTF-32 BE (no BOM)",
            Self::Cp1251 => "CP1251 (Cyrillic ANSI)",
            Self::Koi8U => "KOI8-U (Ukrainian)",
            Self::Koi8R => "KOI8-R (Russian)",
            Self::Cp866 => "CP866 (DOS Cyrillic)",
            Self::Cp1125 => "CP1125 (DOS Ukrainian)",
            Self::Iso8859_5 => "ISO-8859-5 (Cyrillic)",
            Self::Cp1252 => "CP1252 (Western ANSI)",
            Self::Cp1250 => "CP1250 (Central European)",
            Self::Latin1 => "ISO-8859-1 (Latin-1)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingKind {
    Type,
    Back,
    Del,
    Other,
}

#[derive(Debug, Clone)]
struct UndoRecord {
    pos: Pos,
    old_text: String,
    new_text: String,
    sel_before: (Pos, Pos),
    sel_after: (Pos, Pos),
    typing: TypingKind,
    when: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Keyword,
    String,
    Comment,
    Number,
    TypeName,
    Macro,
}

#[derive(Debug, Clone)]
pub struct Document {
    pub lines: Vec<String>,
    pub cur: Pos,
    pub anc: Pos,
    pub want_x: Option<i32>,
    pub default_eol: Eol,
    pub mixed_eol: bool,
    pub encoding: Encoding,
    pub path: Option<std::path::PathBuf>,
    undo_stack: Vec<UndoRecord>,
    undo_idx: usize,
    clean_idx: isize,
}

impl Document {
    pub fn new_empty(default_eol: Eol) -> Self {
        Self {
            lines: vec![String::new()],
            cur: Pos::new(0, 0),
            anc: Pos::new(0, 0),
            want_x: None,
            default_eol,
            mixed_eol: false,
            encoding: Encoding::Utf8,
            path: None,
            undo_stack: Vec::new(),
            undo_idx: 0,
            clean_idx: 0,
        }
    }

    pub fn from_bytes(raw: &[u8], path: Option<std::path::PathBuf>, default_eol: Eol) -> Self {
        let (encoding, text) = decode_bytes(raw);
        let (lines, detected_eol, mixed) = split_lines_detect_eol(&text, default_eol);
        let mut doc = Self {
            lines,
            cur: Pos::new(0, 0),
            anc: Pos::new(0, 0),
            want_x: None,
            default_eol: detected_eol,
            mixed_eol: mixed,
            encoding,
            path,
            undo_stack: Vec::new(),
            undo_idx: 0,
            clean_idx: 0,
        };
        // Classic Notepad `.LOG` feature: append timestamp when opening a `.LOG` file
        if doc.lines.first().map(|s| s.as_str()) == Some(".LOG") && doc.path.is_some() {
            let end = doc.doc_end();
            doc.set_cursor(end, false);
            let stamp = format!("\n{}\n", current_time_date());
            doc.insert_text(&stamp, TypingKind::Other);
        }
        doc
    }

    #[cfg(test)]
    pub fn from_str(content: &str, path: Option<std::path::PathBuf>) -> Self {
        Self::from_bytes(content.as_bytes(), path, Eol::Lf)
    }

    pub fn load_file(path: &Path, default_eol: Eol) -> Result<Self, String> {
        let raw = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self::from_bytes(&raw, Some(path.to_path_buf()), default_eol))
    }

    pub fn joined_text(&self) -> String {
        self.lines.join(self.default_eol.as_str())
    }

    pub fn from_restored(
        text: &str,
        path: Option<std::path::PathBuf>,
        encoding: Encoding,
        default_eol: Eol,
        cur: Pos,
    ) -> Self {
        let (lines, detected_eol, mixed) = split_lines_detect_eol(text, default_eol);
        let mut doc = Self {
            lines,
            cur: Pos::new(0, 0),
            anc: Pos::new(0, 0),
            want_x: None,
            default_eol: if text.is_empty() { default_eol } else { detected_eol },
            mixed_eol: mixed,
            encoding,
            path,
            undo_stack: Vec::new(),
            undo_idx: 0,
            clean_idx: -1,
        };
        let clamped = doc.clamp_pos(cur);
        doc.cur = clamped;
        doc.anc = clamped;
        doc
    }

    pub fn save_to(&mut self, path: &Path) -> Result<(), String> {
        let joined = self.lines.join(self.default_eol.as_str());
        let bytes = encode_bytes(&joined, self.encoding);
        atomic_write(path, &bytes)?;
        self.path = Some(path.to_path_buf());
        self.mixed_eol = false;
        self.set_clean();
        Ok(())
    }

    pub fn title_name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Untitled")
            .to_string()
    }

    pub fn window_title(&self) -> String {
        let star = if self.is_modified() { "*" } else { "" };
        format!("{star}{} - Notepad", self.title_name())
    }

    pub fn is_modified(&self) -> bool {
        self.undo_idx as isize != self.clean_idx
    }

    pub fn set_clean(&mut self) {
        self.clean_idx = self.undo_idx as isize;
        self.break_typing();
    }

    pub fn mark_unsaved(&mut self) {
        self.clean_idx = -1;
    }

    pub fn line_char_len(&self, line: usize) -> usize {
        self.lines.get(line).map(|s| s.chars().count()).unwrap_or(0)
    }

    pub fn clamp_pos(&self, p: Pos) -> Pos {
        let max_l = self.lines.len().saturating_sub(1);
        let l = p.line.min(max_l);
        let c = p.col.min(self.line_char_len(l));
        Pos::new(l, c)
    }

    pub fn doc_end(&self) -> Pos {
        let last = self.lines.len().saturating_sub(1);
        Pos::new(last, self.line_char_len(last))
    }

    pub fn has_selection(&self) -> bool {
        self.cur != self.anc
    }

    pub fn sel_range(&self) -> (Pos, Pos) {
        if self.cur <= self.anc {
            (self.cur, self.anc)
        } else {
            (self.anc, self.cur)
        }
    }

    pub fn set_cursor(&mut self, pos: Pos, keep_anchor: bool) {
        let clamped = self.clamp_pos(pos);
        self.cur = clamped;
        if !keep_anchor {
            self.anc = clamped;
        }
        self.want_x = None;
    }

    pub fn select(&mut self, anc: Pos, cur: Pos) {
        self.anc = self.clamp_pos(anc);
        self.cur = self.clamp_pos(cur);
        self.want_x = None;
    }

    pub fn select_all(&mut self) {
        self.anc = Pos::new(0, 0);
        self.cur = self.doc_end();
        self.want_x = None;
    }

    pub fn text_range(&self, a: Pos, b: Pos) -> String {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        let a = self.clamp_pos(a);
        let b = self.clamp_pos(b);
        if a == b {
            return String::new();
        }
        if a.line == b.line {
            let s = &self.lines[a.line];
            let ba = char_to_byte(s, a.col);
            let bb = char_to_byte(s, b.col);
            return s[ba..bb].to_string();
        }
        let mut out = String::new();
        let first = &self.lines[a.line];
        out.push_str(&first[char_to_byte(first, a.col)..]);
        for l in (a.line + 1)..b.line {
            out.push('\n');
            out.push_str(&self.lines[l]);
        }
        out.push('\n');
        let last = &self.lines[b.line];
        out.push_str(&last[..char_to_byte(last, b.col)]);
        out
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.sel_range();
        self.text_range(a, b)
    }

    pub fn selected_text_for_clipboard(&self) -> String {
        let raw = self.selected_text();
        if self.default_eol == Eol::Lf {
            raw
        } else {
            raw.replace('\n', self.default_eol.as_str())
        }
    }

    pub fn break_typing(&mut self) {
        if let Some(last) = self.undo_stack.last_mut() {
            last.typing = TypingKind::Other;
        }
    }

    pub fn can_undo(&self) -> bool {
        self.undo_idx > 0
    }

    pub fn can_redo(&self) -> bool {
        self.undo_idx < self.undo_stack.len()
    }

    fn apply_raw_replace(&mut self, a: Pos, b: Pos, replacement: &str) -> Pos {
        let a = self.clamp_pos(a);
        let b = self.clamp_pos(b);
        let prefix = {
            let s = &self.lines[a.line];
            s[..char_to_byte(s, a.col)].to_string()
        };
        let suffix = {
            let s = &self.lines[b.line];
            s[char_to_byte(s, b.col)..].to_string()
        };
        let norm = replacement.replace("\r\n", "\n").replace('\r', "\n");
        let parts: Vec<&str> = norm.split('\n').collect();
        let end = if parts.len() == 1 {
            let mut merged = String::with_capacity(prefix.len() + parts[0].len() + suffix.len());
            merged.push_str(&prefix);
            merged.push_str(parts[0]);
            merged.push_str(&suffix);
            let end_col = a.col + parts[0].chars().count();
            self.lines.splice(a.line..=b.line, std::iter::once(merged));
            Pos::new(a.line, end_col)
        } else {
            let mut new_lines = Vec::with_capacity(parts.len());
            new_lines.push(format!("{prefix}{}", parts[0]));
            for mid in &parts[1..parts.len() - 1] {
                new_lines.push((*mid).to_string());
            }
            let last_part = parts[parts.len() - 1];
            let end_col = last_part.chars().count();
            new_lines.push(format!("{last_part}{suffix}"));
            let end_line = a.line + parts.len() - 1;
            self.lines.splice(a.line..=b.line, new_lines);
            Pos::new(end_line, end_col)
        };
        end
    }

    pub fn replace_range(&mut self, a: Pos, b: Pos, text: &str, typing: TypingKind) -> Pos {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        let a = self.clamp_pos(a);
        let b = self.clamp_pos(b);
        let norm = text.replace("\r\n", "\n").replace('\r', "\n");
        let old = self.text_range(a, b);
        if old.is_empty() && norm.is_empty() {
            return a;
        }
        let sel_before = (self.anc, self.cur);
        let end = self.apply_raw_replace(a, b, &norm);
        self.anc = end;
        self.cur = end;
        self.want_x = None;

        let now = Instant::now();
        self.undo_stack.truncate(self.undo_idx);
        if self.clean_idx > self.undo_stack.len() as isize {
            self.clean_idx = -1;
        }

        let mut merged = false;
        if let Some(prev) = self.undo_stack.last_mut() {
            if typing != TypingKind::Other
                && prev.typing == typing
                && self.undo_idx as isize != self.clean_idx
                && now.duration_since(prev.when) < Duration::from_secs(3)
            {
                match typing {
                    TypingKind::Type => {
                        if prev.old_text.is_empty()
                            && old.is_empty()
                            && !norm.contains('\n')
                            && advance_pos(prev.pos, &prev.new_text) == a
                            && !(norm.chars().all(char::is_whitespace)
                                && !prev.new_text.ends_with(char::is_whitespace))
                        {
                            prev.new_text.push_str(&norm);
                            prev.sel_after = (end, end);
                            prev.when = now;
                            merged = true;
                        }
                    }
                    TypingKind::Back => {
                        if prev.new_text.is_empty()
                            && norm.is_empty()
                            && advance_pos(a, &old) == prev.pos
                        {
                            prev.old_text = format!("{old}{}", prev.old_text);
                            prev.pos = a;
                            prev.sel_after = (end, end);
                            prev.when = now;
                            merged = true;
                        }
                    }
                    TypingKind::Del => {
                        if prev.new_text.is_empty() && norm.is_empty() && a == prev.pos {
                            prev.old_text.push_str(&old);
                            prev.sel_after = (end, end);
                            prev.when = now;
                            merged = true;
                        }
                    }
                    TypingKind::Other => {}
                }
            }
        }

        if !merged {
            self.undo_stack.push(UndoRecord {
                pos: a,
                old_text: old,
                new_text: norm,
                sel_before,
                sel_after: (end, end),
                typing,
                when: now,
            });
            if self.undo_stack.len() > 2048 {
                let drop_n = self.undo_stack.len() - 2048;
                self.undo_stack.drain(0..drop_n);
                self.clean_idx -= drop_n as isize;
            }
            self.undo_idx = self.undo_stack.len();
        }
        end
    }

    pub fn insert_text(&mut self, text: &str, typing: TypingKind) {
        let (a, b) = self.sel_range();
        self.replace_range(a, b, text, typing);
    }

    pub fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a != b {
            self.replace_range(a, b, "", TypingKind::Other);
            true
        } else {
            false
        }
    }

    pub fn backspace(&mut self, ctrl: bool) {
        if self.has_selection() {
            self.delete_selection();
        } else if ctrl {
            let a = self.word_left(self.cur);
            if a != self.cur {
                self.replace_range(a, self.cur, "", TypingKind::Other);
            }
        } else if self.cur != Pos::new(0, 0) {
            let a = self.char_left(self.cur);
            self.replace_range(a, self.cur, "", TypingKind::Back);
        }
    }

    pub fn delete_forward(&mut self, ctrl: bool) {
        if self.has_selection() {
            self.delete_selection();
        } else if ctrl {
            let b = self.word_right(self.cur);
            if b != self.cur {
                self.replace_range(self.cur, b, "", TypingKind::Other);
            }
        } else {
            let b = self.char_right(self.cur);
            if b != self.cur {
                self.replace_range(self.cur, b, "", TypingKind::Del);
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        if !self.can_undo() {
            return false;
        }
        self.undo_idx -= 1;
        let rec = self.undo_stack[self.undo_idx].clone();
        let end = advance_pos(rec.pos, &rec.new_text);
        self.apply_raw_replace(rec.pos, end, &rec.old_text);
        self.anc = self.clamp_pos(rec.sel_before.0);
        self.cur = self.clamp_pos(rec.sel_before.1);
        self.want_x = None;
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.can_redo() {
            return false;
        }
        let rec = self.undo_stack[self.undo_idx].clone();
        self.undo_idx += 1;
        let end = advance_pos(rec.pos, &rec.old_text);
        self.apply_raw_replace(rec.pos, end, &rec.new_text);
        self.anc = self.clamp_pos(rec.sel_after.0);
        self.cur = self.clamp_pos(rec.sel_after.1);
        self.want_x = None;
        true
    }

    pub fn char_left(&self, p: Pos) -> Pos {
        if p.col > 0 {
            Pos::new(p.line, p.col - 1)
        } else if p.line > 0 {
            Pos::new(p.line - 1, self.line_char_len(p.line - 1))
        } else {
            p
        }
    }

    pub fn char_right(&self, p: Pos) -> Pos {
        let len = self.line_char_len(p.line);
        if p.col < len {
            Pos::new(p.line, p.col + 1)
        } else if p.line + 1 < self.lines.len() {
            Pos::new(p.line + 1, 0)
        } else {
            p
        }
    }

    fn char_class(ch: char) -> u8 {
        if ch.is_alphanumeric() || ch == '_' {
            1
        } else if ch.is_whitespace() {
            0
        } else {
            2
        }
    }

    pub fn word_left(&self, p: Pos) -> Pos {
        if p.col == 0 {
            return if p.line > 0 {
                Pos::new(p.line - 1, self.line_char_len(p.line - 1))
            } else {
                p
            };
        }
        let chars: Vec<char> = self.lines[p.line].chars().collect();
        let mut c = p.col.min(chars.len());
        while c > 0 && chars[c - 1].is_whitespace() {
            c -= 1;
        }
        if c == 0 {
            return Pos::new(p.line, 0);
        }
        let cls = Self::char_class(chars[c - 1]);
        while c > 0 && Self::char_class(chars[c - 1]) == cls {
            c -= 1;
        }
        Pos::new(p.line, c)
    }

    pub fn word_right(&self, p: Pos) -> Pos {
        let chars: Vec<char> = self.lines[p.line].chars().collect();
        let mut c = p.col.min(chars.len());
        if c >= chars.len() {
            return if p.line + 1 < self.lines.len() {
                Pos::new(p.line + 1, 0)
            } else {
                p
            };
        }
        let cls = Self::char_class(chars[c]);
        while c < chars.len() && cls != 0 && Self::char_class(chars[c]) == cls {
            c += 1;
        }
        while c < chars.len() && chars[c].is_whitespace() {
            c += 1;
        }
        Pos::new(p.line, c)
    }

    /// Double-click word selection matching `editor.py::word_at`.
    pub fn word_at(&self, p: Pos) -> (Pos, Pos) {
        let p = self.clamp_pos(p);
        let chars: Vec<char> = self.lines[p.line].chars().collect();
        if chars.is_empty() {
            return (p, p);
        }
        let mut i = p.col.min(chars.len() - 1);
        if p.col > 0
            && (p.col >= chars.len()
                || (Self::char_class(chars[p.col]) == 0 && Self::char_class(chars[p.col - 1]) != 0))
        {
            i = p.col - 1;
        }
        let cls = Self::char_class(chars[i]);
        let mut a = i;
        while a > 0 && Self::char_class(chars[a - 1]) == cls {
            a -= 1;
        }
        let mut b = i + 1;
        while b < chars.len() && Self::char_class(chars[b]) == cls {
            b += 1;
        }
        (Pos::new(p.line, a), Pos::new(p.line, b))
    }

    /// Triple-click line selection (selects entire line).
    pub fn line_range(&self, line: usize) -> (Pos, Pos) {
        let l = line.min(self.lines.len().saturating_sub(1));
        (Pos::new(l, 0), Pos::new(l, self.line_char_len(l)))
    }

    // ---- Find & Replace ------------------------------------------------------------------------

    pub fn find_matches_in_line(&self, line_idx: usize, query: &str, match_case: bool) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        if query.is_empty() || line_idx >= self.lines.len() {
            return out;
        }
        let line = &self.lines[line_idx];
        if match_case {
            let q_chars = query.chars().count();
            let mut search_from = 0usize;
            while search_from <= line.len() {
                if let Some(rel) = line[search_from..].find(query) {
                    let bpos = search_from + rel;
                    let cpos = line[..bpos].chars().count();
                    out.push((cpos, cpos + q_chars));
                    search_from = bpos + query.len().max(1);
                } else {
                    break;
                }
            }
        } else {
            let line_chars: Vec<char> = line.chars().flat_map(char::to_lowercase).collect();
            let q_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
            if q_chars.is_empty() || q_chars.len() > line_chars.len() {
                return out;
            }
            // Fast char-indexed scan (handles Latin + Ukrainian Cyrillic exact 1:1 case folding)
            let orig_chars: Vec<char> = line.chars().collect();
            let orig_lower: Vec<String> = orig_chars.iter().map(|c| c.to_lowercase().to_string()).collect();
            let q_lower: String = query.to_lowercase();
            let q_char_len = query.chars().count();
            if orig_chars.len() >= q_char_len {
                let mut idx = 0usize;
                while idx + q_char_len <= orig_chars.len() {
                    let mut cand = String::new();
                    for s in &orig_lower[idx..idx + q_char_len] {
                        cand.push_str(s);
                    }
                    if cand == q_lower {
                        out.push((idx, idx + q_char_len));
                        idx += q_char_len.max(1);
                    } else {
                        idx += 1;
                    }
                }
            }
        }
        out
    }

    pub fn count_matches(&self, query: &str, match_case: bool) -> usize {
        if query.is_empty() {
            return 0;
        }
        (0..self.lines.len())
            .map(|l| self.find_matches_in_line(l, query, match_case).len())
            .sum()
    }

    pub fn find(
        &self,
        query: &str,
        match_case: bool,
        forward: bool,
        wrap: bool,
        start_override: Option<Pos>,
    ) -> Option<(Pos, Pos)> {
        if query.is_empty() {
            return None;
        }
        let (s0, s1) = self.sel_range();
        let start = start_override.unwrap_or(if forward { s1 } else { s0 });

        let search_from = |from: Pos, fwd: bool| -> Option<(Pos, Pos)> {
            if fwd {
                for l in from.line..self.lines.len() {
                    for (c0, c1) in self.find_matches_in_line(l, query, match_case) {
                        if l > from.line || c0 >= from.col {
                            return Some((Pos::new(l, c0), Pos::new(l, c1)));
                        }
                    }
                }
            } else {
                for l in (0..=from.line).rev() {
                    let matches = self.find_matches_in_line(l, query, match_case);
                    for &(c0, c1) in matches.iter().rev() {
                        if l < from.line || c1 <= from.col {
                            return Some((Pos::new(l, c0), Pos::new(l, c1)));
                        }
                    }
                }
            }
            None
        };

        if let Some(hit) = search_from(start, forward) {
            return Some(hit);
        }
        if wrap {
            let wrap_start = if forward { Pos::new(0, 0) } else { self.doc_end() };
            return search_from(wrap_start, forward);
        }
        None
    }

    pub fn replace_current(&mut self, query: &str, repl: &str, match_case: bool, wrap: bool) -> bool {
        if query.is_empty() {
            return false;
        }
        let (a, b) = self.sel_range();
        let mut did = false;
        if a != b && a.line == b.line {
            let sel = self.text_range(a, b);
            let eq = if match_case {
                sel == query
            } else {
                sel.to_lowercase() == query.to_lowercase()
            };
            if eq {
                self.break_typing();
                self.replace_range(a, b, repl, TypingKind::Other);
                did = true;
            }
        }
        if let Some((ha, hb)) = self.find(query, match_case, true, wrap, None) {
            self.select(ha, hb);
            return true;
        }
        did
    }

    pub fn replace_all(&mut self, query: &str, repl: &str, match_case: bool) -> usize {
        if query.is_empty() {
            return 0;
        }
        let mut total = 0usize;
        let mut new_full = String::new();
        for l in 0..self.lines.len() {
            if l > 0 {
                new_full.push('\n');
            }
            let matches = self.find_matches_in_line(l, query, match_case);
            if matches.is_empty() {
                new_full.push_str(&self.lines[l]);
            } else {
                let s = &self.lines[l];
                let mut last_c = 0usize;
                for (c0, c1) in matches {
                    let b0 = char_to_byte(s, last_c);
                    let b1 = char_to_byte(s, c0);
                    new_full.push_str(&s[b0..b1]);
                    new_full.push_str(repl);
                    last_c = c1;
                    total += 1;
                }
                new_full.push_str(&s[char_to_byte(s, last_c)..]);
            }
        }
        if total > 0 {
            let end = self.doc_end();
            self.break_typing();
            self.replace_range(Pos::new(0, 0), end, &new_full, TypingKind::Other);
        }
        total
    }

    pub fn convert_eol(&mut self, eol: Eol) {
        if self.default_eol != eol || self.mixed_eol {
            self.default_eol = eol;
            self.mixed_eol = false;
            self.mark_unsaved();
        }
    }

    pub fn detected_lang_name(&self) -> &'static str {
        let ext = self
            .path
            .as_ref()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => "Rust",
            "py" => "Python",
            "c" | "h" => "C",
            "cpp" | "cc" | "cxx" | "hpp" => "C++",
            "js" | "mjs" | "jsx" => "JavaScript",
            "ts" | "tsx" => "TypeScript",
            "json" => "JSON",
            "toml" | "ini" | "cfg" | "conf" => "INI",
            "sh" | "bash" | "zsh" => "Shell",
            "md" | "markdown" => "Markdown",
            "xml" | "html" | "htm" | "svg" => "XML/HTML",
            "yaml" | "yml" => "YAML",
            _ => {
                if let Some(first) = self.lines.first() {
                    if first.starts_with("#!/") && first.contains("python") {
                        return "Python";
                    }
                    if first.starts_with("#!/") {
                        return "Shell";
                    }
                    if first.starts_with("# ") {
                        return "Markdown";
                    }
                }
                "Plain Text"
            }
        }
    }
}

pub fn char_to_byte(s: &str, col: usize) -> usize {
    if col == 0 {
        return 0;
    }
    s.char_indices().nth(col).map(|(b, _)| b).unwrap_or(s.len())
}

fn advance_pos(start: Pos, text: &str) -> Pos {
    if text.is_empty() {
        return start;
    }
    let mut nl = 0usize;
    let mut last_len = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            nl += 1;
            last_len = 0;
        } else {
            last_len += 1;
        }
    }
    if nl == 0 {
        Pos::new(start.line, start.col + last_len)
    } else {
        Pos::new(start.line + nl, last_len)
    }
}

// Pure-Rust 128-entry single-byte codepage tables for bytes 0x80..=0xFF (0xFFFD = undefined).
const TABLE_CP1251: [u16; 128] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021,
    0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C, 0x040B, 0x040F,
    0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0xFFFD, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F,
    0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7,
    0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7,
    0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
    0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F,
    0x0420, 0x0421, 0x0422, 0x0423, 0x0424, 0x0425, 0x0426, 0x0427,
    0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437,
    0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E, 0x043F,
    0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
];
const TABLE_KOI8_U: [u16; 128] = [
    0x2500, 0x2502, 0x250C, 0x2510, 0x2514, 0x2518, 0x251C, 0x2524,
    0x252C, 0x2534, 0x253C, 0x2580, 0x2584, 0x2588, 0x258C, 0x2590,
    0x2591, 0x2592, 0x2593, 0x2320, 0x25A0, 0x2219, 0x221A, 0x2248,
    0x2264, 0x2265, 0x00A0, 0x2321, 0x00B0, 0x00B2, 0x00B7, 0x00F7,
    0x2550, 0x2551, 0x2552, 0x0451, 0x0454, 0x2554, 0x0456, 0x0457,
    0x2557, 0x2558, 0x2559, 0x255A, 0x255B, 0x0491, 0x255D, 0x255E,
    0x255F, 0x2560, 0x2561, 0x0401, 0x0404, 0x2563, 0x0406, 0x0407,
    0x2566, 0x2567, 0x2568, 0x2569, 0x256A, 0x0490, 0x256C, 0x00A9,
    0x044E, 0x0430, 0x0431, 0x0446, 0x0434, 0x0435, 0x0444, 0x0433,
    0x0445, 0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E,
    0x043F, 0x044F, 0x0440, 0x0441, 0x0442, 0x0443, 0x0436, 0x0432,
    0x044C, 0x044B, 0x0437, 0x0448, 0x044D, 0x0449, 0x0447, 0x044A,
    0x042E, 0x0410, 0x0411, 0x0426, 0x0414, 0x0415, 0x0424, 0x0413,
    0x0425, 0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E,
    0x041F, 0x042F, 0x0420, 0x0421, 0x0422, 0x0423, 0x0416, 0x0412,
    0x042C, 0x042B, 0x0417, 0x0428, 0x042D, 0x0429, 0x0427, 0x042A,
];
const TABLE_KOI8_R: [u16; 128] = [
    0x2500, 0x2502, 0x250C, 0x2510, 0x2514, 0x2518, 0x251C, 0x2524,
    0x252C, 0x2534, 0x253C, 0x2580, 0x2584, 0x2588, 0x258C, 0x2590,
    0x2591, 0x2592, 0x2593, 0x2320, 0x25A0, 0x2219, 0x221A, 0x2248,
    0x2264, 0x2265, 0x00A0, 0x2321, 0x00B0, 0x00B2, 0x00B7, 0x00F7,
    0x2550, 0x2551, 0x2552, 0x0451, 0x2553, 0x2554, 0x2555, 0x2556,
    0x2557, 0x2558, 0x2559, 0x255A, 0x255B, 0x255C, 0x255D, 0x255E,
    0x255F, 0x2560, 0x2561, 0x0401, 0x2562, 0x2563, 0x2564, 0x2565,
    0x2566, 0x2567, 0x2568, 0x2569, 0x256A, 0x256B, 0x256C, 0x00A9,
    0x044E, 0x0430, 0x0431, 0x0446, 0x0434, 0x0435, 0x0444, 0x0433,
    0x0445, 0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E,
    0x043F, 0x044F, 0x0440, 0x0441, 0x0442, 0x0443, 0x0436, 0x0432,
    0x044C, 0x044B, 0x0437, 0x0448, 0x044D, 0x0449, 0x0447, 0x044A,
    0x042E, 0x0410, 0x0411, 0x0426, 0x0414, 0x0415, 0x0424, 0x0413,
    0x0425, 0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E,
    0x041F, 0x042F, 0x0420, 0x0421, 0x0422, 0x0423, 0x0416, 0x0412,
    0x042C, 0x042B, 0x0417, 0x0428, 0x042D, 0x0429, 0x0427, 0x042A,
];
const TABLE_CP866: [u16; 128] = [
    0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F,
    0x0420, 0x0421, 0x0422, 0x0423, 0x0424, 0x0425, 0x0426, 0x0427,
    0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437,
    0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E, 0x043F,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x2561, 0x2562, 0x2556,
    0x2555, 0x2563, 0x2551, 0x2557, 0x255D, 0x255C, 0x255B, 0x2510,
    0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x255E, 0x255F,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x2567,
    0x2568, 0x2564, 0x2565, 0x2559, 0x2558, 0x2552, 0x2553, 0x256B,
    0x256A, 0x2518, 0x250C, 0x2588, 0x2584, 0x258C, 0x2590, 0x2580,
    0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
    0x0401, 0x0451, 0x0404, 0x0454, 0x0407, 0x0457, 0x040E, 0x045E,
    0x00B0, 0x2219, 0x00B7, 0x221A, 0x2116, 0x00A4, 0x25A0, 0x00A0,
];
const TABLE_CP1125: [u16; 128] = [
    0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F,
    0x0420, 0x0421, 0x0422, 0x0423, 0x0424, 0x0425, 0x0426, 0x0427,
    0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437,
    0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E, 0x043F,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x2561, 0x2562, 0x2556,
    0x2555, 0x2563, 0x2551, 0x2557, 0x255D, 0x255C, 0x255B, 0x2510,
    0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x255E, 0x255F,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x2567,
    0x2568, 0x2564, 0x2565, 0x2559, 0x2558, 0x2552, 0x2553, 0x256B,
    0x256A, 0x2518, 0x250C, 0x2588, 0x2584, 0x258C, 0x2590, 0x2580,
    0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
    0x0401, 0x0451, 0x0490, 0x0491, 0x0404, 0x0454, 0x0406, 0x0456,
    0x0407, 0x0457, 0x00B7, 0x221A, 0x2116, 0x00A4, 0x25A0, 0x00A0,
];
const TABLE_ISO8859_5: [u16; 128] = [
    0x0080, 0x0081, 0x0082, 0x0083, 0x0084, 0x0085, 0x0086, 0x0087,
    0x0088, 0x0089, 0x008A, 0x008B, 0x008C, 0x008D, 0x008E, 0x008F,
    0x0090, 0x0091, 0x0092, 0x0093, 0x0094, 0x0095, 0x0096, 0x0097,
    0x0098, 0x0099, 0x009A, 0x009B, 0x009C, 0x009D, 0x009E, 0x009F,
    0x00A0, 0x0401, 0x0402, 0x0403, 0x0404, 0x0405, 0x0406, 0x0407,
    0x0408, 0x0409, 0x040A, 0x040B, 0x040C, 0x00AD, 0x040E, 0x040F,
    0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F,
    0x0420, 0x0421, 0x0422, 0x0423, 0x0424, 0x0425, 0x0426, 0x0427,
    0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437,
    0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E, 0x043F,
    0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
    0x2116, 0x0451, 0x0452, 0x0453, 0x0454, 0x0455, 0x0456, 0x0457,
    0x0458, 0x0459, 0x045A, 0x045B, 0x045C, 0x00A7, 0x045E, 0x045F,
];
const TABLE_CP1252: [u16; 128] = [
    0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021,
    0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD,
    0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
    0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4, 0x00A5, 0x00A6, 0x00A7,
    0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7,
    0x00B8, 0x00B9, 0x00BA, 0x00BB, 0x00BC, 0x00BD, 0x00BE, 0x00BF,
    0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7,
    0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF,
    0x00D0, 0x00D1, 0x00D2, 0x00D3, 0x00D4, 0x00D5, 0x00D6, 0x00D7,
    0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF,
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7,
    0x00E8, 0x00E9, 0x00EA, 0x00EB, 0x00EC, 0x00ED, 0x00EE, 0x00EF,
    0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7,
    0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x00FF,
];
const TABLE_CP1250: [u16; 128] = [
    0x20AC, 0xFFFD, 0x201A, 0xFFFD, 0x201E, 0x2026, 0x2020, 0x2021,
    0xFFFD, 0x2030, 0x0160, 0x2039, 0x015A, 0x0164, 0x017D, 0x0179,
    0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0xFFFD, 0x2122, 0x0161, 0x203A, 0x015B, 0x0165, 0x017E, 0x017A,
    0x00A0, 0x02C7, 0x02D8, 0x0141, 0x00A4, 0x0104, 0x00A6, 0x00A7,
    0x00A8, 0x00A9, 0x015E, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x017B,
    0x00B0, 0x00B1, 0x02DB, 0x0142, 0x00B4, 0x00B5, 0x00B6, 0x00B7,
    0x00B8, 0x0105, 0x015F, 0x00BB, 0x013D, 0x02DD, 0x013E, 0x017C,
    0x0154, 0x00C1, 0x00C2, 0x0102, 0x00C4, 0x0139, 0x0106, 0x00C7,
    0x010C, 0x00C9, 0x0118, 0x00CB, 0x011A, 0x00CD, 0x00CE, 0x010E,
    0x0110, 0x0143, 0x0147, 0x00D3, 0x00D4, 0x0150, 0x00D6, 0x00D7,
    0x0158, 0x016E, 0x00DA, 0x0170, 0x00DC, 0x00DD, 0x0162, 0x00DF,
    0x0155, 0x00E1, 0x00E2, 0x0103, 0x00E4, 0x013A, 0x0107, 0x00E7,
    0x010D, 0x00E9, 0x0119, 0x00EB, 0x011B, 0x00ED, 0x00EE, 0x010F,
    0x0111, 0x0144, 0x0148, 0x00F3, 0x00F4, 0x0151, 0x00F6, 0x00F7,
    0x0159, 0x016F, 0x00FA, 0x0171, 0x00FC, 0x00FD, 0x0163, 0x02D9,
];

fn single_byte_table(enc: Encoding) -> Option<&'static [u16; 128]> {
    match enc {
        Encoding::Cp1251 => Some(&TABLE_CP1251),
        Encoding::Koi8U => Some(&TABLE_KOI8_U),
        Encoding::Koi8R => Some(&TABLE_KOI8_R),
        Encoding::Cp866 => Some(&TABLE_CP866),
        Encoding::Cp1125 => Some(&TABLE_CP1125),
        Encoding::Iso8859_5 => Some(&TABLE_ISO8859_5),
        Encoding::Cp1252 => Some(&TABLE_CP1252),
        Encoding::Cp1250 => Some(&TABLE_CP1250),
        _ => None,
    }
}

fn decode_table(raw: &[u8], table: &[u16; 128]) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b < 0x80 {
            out.push(b as char);
        } else {
            let cp = table[(b - 0x80) as usize];
            out.push(char::from_u32(u32::from(cp)).unwrap_or('\u{FFFD}'));
        }
    }
    out
}

fn encode_table(text: &str, table: &[u16; 128]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let cp = ch as u32;
        if cp < 0x80 {
            out.push(cp as u8);
        } else if cp <= 0xFFFF {
            let target = cp as u16;
            if let Some(pos) = table.iter().position(|&v| v == target && v != 0xFFFD) {
                out.push(0x80 + pos as u8);
            } else {
                out.push(b'?');
            }
        } else {
            out.push(b'?');
        }
    }
    out
}

fn decode_utf16(bytes: &[u8], le: bool) -> String {
    let u16s: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if le {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&u16s)
}

fn decode_utf32(bytes: &[u8], le: bool) -> String {
    let mut out = String::with_capacity(bytes.len() / 4);
    for c in bytes.chunks_exact(4) {
        let cp = if le {
            u32::from_le_bytes([c[0], c[1], c[2], c[3]])
        } else {
            u32::from_be_bytes([c[0], c[1], c[2], c[3]])
        };
        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
    }
    out
}

fn utf32_strict_ok(bytes: &[u8], le: bool) -> bool {
    let n = bytes.len().min(65536) & !3;
    for c in bytes[..n].chunks_exact(4) {
        let cp = if le {
            u32::from_le_bytes([c[0], c[1], c[2], c[3]])
        } else {
            u32::from_be_bytes([c[0], c[1], c[2], c[3]])
        };
        if char::from_u32(cp).is_none() {
            return false;
        }
    }
    true
}

fn utf16_guess_nobom(sample: &[u8]) -> Option<Encoding> {
    let n = sample.len() / 2;
    if n < 2 {
        return None;
    }
    let mut even_nul = 0usize;
    let mut odd_nul = 0usize;
    for c in sample[..n * 2].chunks_exact(2) {
        if c[0] == 0 {
            even_nul += 1;
        }
        if c[1] == 0 {
            odd_nul += 1;
        }
    }
    let nf = n as f64;
    if (odd_nul as f64) > 0.35 * nf && (even_nul as f64) < 0.02 * nf {
        return Some(Encoding::Utf16LeNoBom);
    }
    if (even_nul as f64) > 0.35 * nf && (odd_nul as f64) < 0.02 * nf {
        return Some(Encoding::Utf16BeNoBom);
    }
    None
}

fn is_cyrillic(c: char) -> bool {
    ('\u{0400}'..='\u{04FF}').contains(&c)
}

fn cyrillic_freq(c: char) -> Option<f64> {
    // Max(Ukrainian, Russian) prose letter frequencies (per cent), matching Python textio.py.
    match c {
        'о' => Some(11.0),
        'е' => Some(8.5),
        'а' => Some(8.4),
        'и' => Some(7.4),
        'н' => Some(6.7),
        'т' => Some(6.3),
        'і' => Some(5.7),
        'с' => Some(5.5),
        'в' => Some(5.4),
        'р' => Some(4.7),
        'л' => Some(4.4),
        'к' => Some(3.8),
        'у' => Some(3.4),
        'д' => Some(3.2),
        'м' => Some(3.2),
        'п' => Some(2.8),
        'я' => Some(2.4),
        'з' => Some(2.3),
        'ь' => Some(2.2),
        'ы' => Some(1.9),
        'б' => Some(1.8),
        'г' => Some(1.7),
        'ч' => Some(1.4),
        'й' => Some(1.3),
        'х' => Some(1.2),
        'ж' => Some(0.9),
        'ц' => Some(0.9),
        'ї' => Some(0.8),
        'ш' => Some(0.8),
        'ю' => Some(0.8),
        'щ' => Some(0.6),
        'є' => Some(0.4),
        'ф' => Some(0.3),
        'э' => Some(0.3),
        'ґ' => Some(0.05),
        'ъ' => Some(0.05),
        'ё' => Some(0.05),
        _ => None,
    }
}

fn score_decoded_sample(text: &str) -> f64 {
    const FREQ_MAX: f64 = 11.0;
    let mut score = 0.0f64;

    let mut word = Vec::new();
    let flush_word = |word: &mut Vec<char>, score: &mut f64| {
        if word.is_empty() {
            return;
        }
        if !word.iter().all(|c| c.is_ascii()) {
            let len = word.len();
            let cyr = word.iter().filter(|&&c| is_cyrillic(c)).count();
            let lat = word.iter().filter(|&&c| c.is_ascii()).count();
            let other = len - cyr - lat;
            if cyr > 0 && (lat > 0 || other > 0) {
                *score -= 4.0 * (len as f64);
            } else {
                let all_lower = word.iter().all(|c| c.is_lowercase());
                let all_upper = word.iter().all(|c| c.is_uppercase());
                let title_case = word[0].is_uppercase()
                    && word[1..].iter().all(|c| c.is_lowercase());
                if !(all_lower || all_upper || title_case) {
                    *score -= 3.0 * (len as f64);
                } else if cyr > 0 {
                    for &ch in word.iter() {
                        for lc in ch.to_lowercase() {
                            if let Some(f) = cyrillic_freq(lc) {
                                *score += 1.0 + f / FREQ_MAX;
                            } else {
                                *score -= 1.0;
                            }
                        }
                    }
                } else if other * 2 <= len {
                    *score += 0.5 * (len as f64);
                } else {
                    *score -= other as f64;
                }
            }
        }
        word.clear();
    };

    for ch in text.chars() {
        if ch.is_alphabetic() {
            word.push(ch);
        } else {
            flush_word(&mut word, &mut score);
            if ch > '\u{007F}' && !ch.is_whitespace() {
                score -= 1.5;
            }
            if ch == '\u{FFFD}' {
                score -= 6.0;
            }
        }
    }
    flush_word(&mut word, &mut score);
    score
}

pub fn guess_legacy_encoding(raw: &[u8]) -> Encoding {
    const CANDIDATES: [Encoding; 8] = [
        Encoding::Cp1251,
        Encoding::Koi8U,
        Encoding::Koi8R,
        Encoding::Cp866,
        Encoding::Cp1125,
        Encoding::Iso8859_5,
        Encoding::Cp1252,
        Encoding::Cp1250,
    ];
    let sample = &raw[..raw.len().min(256 * 1024)];
    let mut best = Encoding::Cp1251;
    let mut best_score = f64::NEG_INFINITY;
    for enc in CANDIDATES {
        let decoded = decode_with(sample, enc);
        let s = score_decoded_sample(&decoded);
        if s > best_score + 1e-9 {
            best = enc;
            best_score = s;
        }
    }
    best
}

pub fn detect_encoding(raw: &[u8]) -> Encoding {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Encoding::Utf8Bom;
    }
    // Check UTF-32 BOMs BEFORE UTF-16 LE BOM because FF FE 00 00 starts with FF FE!
    if raw.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        && raw.len() % 4 == 0
        && utf32_strict_ok(&raw[4..], true)
    {
        return Encoding::Utf32Le;
    }
    if raw.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        && raw.len() % 4 == 0
        && utf32_strict_ok(&raw[4..], false)
    {
        return Encoding::Utf32Be;
    }
    if raw.starts_with(&[0xFF, 0xFE]) {
        return Encoding::Utf16Le;
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        return Encoding::Utf16Be;
    }
    if raw.is_empty() {
        return Encoding::Utf8;
    }
    let sample = &raw[..raw.len().min(65536)];
    if sample.contains(&0) {
        if let Some(g) = utf16_guess_nobom(sample) {
            return g;
        }
        return Encoding::Latin1;
    }
    if raw.is_ascii() || std::str::from_utf8(raw).is_ok() {
        return Encoding::Utf8;
    }
    guess_legacy_encoding(raw)
}

pub fn decode_with(raw: &[u8], enc: Encoding) -> String {
    match enc {
        Encoding::Utf8 => String::from_utf8_lossy(raw).into_owned(),
        Encoding::Utf8Bom => {
            let rest = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
            String::from_utf8_lossy(rest).into_owned()
        }
        Encoding::Utf16Le => {
            let rest = raw.strip_prefix(&[0xFF, 0xFE]).unwrap_or(raw);
            decode_utf16(rest, true)
        }
        Encoding::Utf16Be => {
            let rest = raw.strip_prefix(&[0xFE, 0xFF]).unwrap_or(raw);
            decode_utf16(rest, false)
        }
        Encoding::Utf16LeNoBom => decode_utf16(raw, true),
        Encoding::Utf16BeNoBom => decode_utf16(raw, false),
        Encoding::Utf32Le => {
            let rest = raw.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]).unwrap_or(raw);
            decode_utf32(rest, true)
        }
        Encoding::Utf32Be => {
            let rest = raw.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]).unwrap_or(raw);
            decode_utf32(rest, false)
        }
        Encoding::Utf32LeNoBom => decode_utf32(raw, true),
        Encoding::Utf32BeNoBom => decode_utf32(raw, false),
        Encoding::Latin1 => raw.iter().map(|&b| b as char).collect(),
        other => {
            if let Some(tbl) = single_byte_table(other) {
                decode_table(raw, tbl)
            } else {
                String::from_utf8_lossy(raw).into_owned()
            }
        }
    }
}

pub fn decode_bytes(raw: &[u8]) -> (Encoding, String) {
    let enc = detect_encoding(raw);
    let text = decode_with(raw, enc);
    (enc, text)
}

pub fn encode_bytes(text: &str, enc: Encoding) -> Vec<u8> {
    match enc {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Bom => {
            let mut v = Vec::with_capacity(text.len() + 3);
            v.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            v.extend_from_slice(text.as_bytes());
            v
        }
        Encoding::Utf16Le => {
            let mut v = vec![0xFF, 0xFE];
            for u in text.encode_utf16() {
                v.extend_from_slice(&u.to_le_bytes());
            }
            v
        }
        Encoding::Utf16Be => {
            let mut v = vec![0xFE, 0xFF];
            for u in text.encode_utf16() {
                v.extend_from_slice(&u.to_be_bytes());
            }
            v
        }
        Encoding::Utf16LeNoBom => {
            let mut v = Vec::with_capacity(text.len() * 2);
            for u in text.encode_utf16() {
                v.extend_from_slice(&u.to_le_bytes());
            }
            v
        }
        Encoding::Utf16BeNoBom => {
            let mut v = Vec::with_capacity(text.len() * 2);
            for u in text.encode_utf16() {
                v.extend_from_slice(&u.to_be_bytes());
            }
            v
        }
        Encoding::Utf32Le => {
            let mut v = vec![0xFF, 0xFE, 0x00, 0x00];
            for ch in text.chars() {
                v.extend_from_slice(&(ch as u32).to_le_bytes());
            }
            v
        }
        Encoding::Utf32Be => {
            let mut v = vec![0x00, 0x00, 0xFE, 0xFF];
            for ch in text.chars() {
                v.extend_from_slice(&(ch as u32).to_be_bytes());
            }
            v
        }
        Encoding::Utf32LeNoBom => {
            let mut v = Vec::with_capacity(text.len() * 4);
            for ch in text.chars() {
                v.extend_from_slice(&(ch as u32).to_le_bytes());
            }
            v
        }
        Encoding::Utf32BeNoBom => {
            let mut v = Vec::with_capacity(text.len() * 4);
            for ch in text.chars() {
                v.extend_from_slice(&(ch as u32).to_be_bytes());
            }
            v
        }
        Encoding::Latin1 => text
            .chars()
            .map(|c| if (c as u32) <= 0xFF { c as u8 } else { b'?' })
            .collect(),
        other => {
            if let Some(tbl) = single_byte_table(other) {
                encode_table(text, tbl)
            } else {
                text.as_bytes().to_vec()
            }
        }
    }
}

fn split_lines_detect_eol(text: &str, default_eol: Eol) -> (Vec<String>, Eol, bool) {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut n_lf = 0usize;
    let mut n_crlf = 0usize;
    let mut n_cr = 0usize;

    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut start = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                cur.push_str(&text[start..i]);
                lines.push(std::mem::take(&mut cur));
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    n_crlf += 1;
                    i += 2;
                } else {
                    n_cr += 1;
                    i += 1;
                }
                start = i;
            }
            b'\n' => {
                cur.push_str(&text[start..i]);
                lines.push(std::mem::take(&mut cur));
                n_lf += 1;
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    cur.push_str(&text[start..]);
    lines.push(cur);

    let kinds = usize::from(n_lf > 0) + usize::from(n_crlf > 0) + usize::from(n_cr > 0);
    let eol = if kinds == 0 {
        default_eol
    } else if n_crlf >= n_lf && n_crlf >= n_cr {
        Eol::CrLf
    } else if n_cr > n_lf {
        Eol::Cr
    } else {
        Eol::Lf
    };
    (lines, eol, kinds > 1)
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("doc");
    let pid = std::process::id();
    let tmp = parent.join(format!(".{fname}.{pid}.nptmp"));
    let mut f = fs::File::create(&tmp).map_err(|e| format!("create temp: {e}"))?;
    f.write_all(data).map_err(|e| format!("write: {e}"))?;
    f.sync_all().map_err(|e| format!("fsync: {e}"))?;
    drop(f);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename: {e}")
    })
}

pub fn current_time_date() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:02}:{:02} {:02}.{:02}.{:04}",
            tm.tm_hour,
            tm.tm_min,
            tm.tm_mday,
            tm.tm_mon + 1,
            tm.tm_year + 1900
        )
    }
}

/// Lightweight single-line syntax tokenizer for Super User Mode (`View > Super User Mode`).
pub fn tokenize_line(line: &str, lang: &str) -> Vec<(usize, usize, TokenKind)> {
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    if n == 0 || lang == "Plain Text" {
        return spans;
    }

    let hash_comment = matches!(lang, "Python" | "Shell" | "INI" | "YAML");
    let slash_comment = matches!(lang, "Rust" | "C" | "C++" | "JavaScript" | "TypeScript");

    if lang == "Markdown" && chars.first() == Some(&'#') {
        spans.push((0, n, TokenKind::Keyword));
        return spans;
    }

    let keywords: &[&str] = match lang {
        "Rust" => &[
            "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "for", "while", "loop",
            "if", "else", "match", "return", "use", "mod", "const", "static", "true", "false",
            "self", "Self", "as", "in", "where", "async", "await", "unsafe",
        ],
        "Python" => &[
            "def", "class", "import", "from", "as", "if", "elif", "else", "for", "while", "return",
            "yield", "try", "except", "finally", "with", "True", "False", "None", "and", "or",
            "not", "in", "is", "lambda", "pass", "break", "continue",
        ],
        "C" | "C++" => &[
            "int", "char", "void", "bool", "float", "double", "const", "static", "struct", "class",
            "return", "if", "else", "for", "while", "switch", "case", "break", "continue",
            "include", "define", "true", "false", "nullptr",
        ],
        "JavaScript" | "TypeScript" => &[
            "function", "const", "let", "var", "return", "if", "else", "for", "while", "class",
            "import", "export", "from", "true", "false", "null", "undefined", "async", "await",
        ],
        "Shell" => &[
            "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "case",
            "esac", "function", "local", "export", "return", "exit",
        ],
        "JSON" => &["true", "false", "null"],
        _ => &[],
    };

    let mut i = 0usize;
    while i < n {
        let ch = chars[i];
        if hash_comment && ch == '#' {
            spans.push((i, n, TokenKind::Comment));
            break;
        }
        if slash_comment && ch == '/' && i + 1 < n && chars[i + 1] == '/' {
            spans.push((i, n, TokenKind::Comment));
            break;
        }
        if ch == '"' || ch == '\'' {
            let start = i;
            let q = ch;
            i += 1;
            while i < n {
                if chars[i] == '\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push((start, i, TokenKind::String));
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            spans.push((start, i, TokenKind::Number));
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if keywords.contains(&word.as_str()) {
                spans.push((start, i, TokenKind::Keyword));
            } else if i < n && chars[i] == '!' {
                spans.push((start, i + 1, TokenKind::Macro));
                i += 1;
            } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                spans.push((start, i, TokenKind::TypeName));
            }
            continue;
        }
        i += 1;
    }
    spans
}
