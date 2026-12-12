//! Text document buffer, cursor & selection model, multi-level undo/redo with typing
//! coalescing, word boundaries, find/replace, atomic file I/O, and JSON formatting.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::syntax::{self, SyntaxLang};

pub const MAX_DOC_BYTES: u64 = 128 * 1024 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
/// Source of [`Document::rev`]: unique across every document of the process, so a layout cache
/// keyed on it never mistakes a freshly opened file for the previous one.
static REV_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_rev() -> u64 {
    REV_SEQ.fetch_add(1, Ordering::Relaxed)
}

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
            Self::Koi8R => "KOI8-R (Cyrillic)",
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
    rev: u64,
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
            rev: next_rev(),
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
            rev: next_rev(),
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
        let raw = read_regular_capped(path, MAX_DOC_BYTES)?;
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
            rev: next_rev(),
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
            .map(|s| s.to_string())
            .unwrap_or_else(|| nfua_common_rs::i18n::tr("Untitled").to_string())
    }

    pub fn window_title(&self) -> String {
        let star = if self.is_modified() { "*" } else { "" };
        format!(
            "{star}{} - {}",
            self.title_name(),
            nfua_common_rs::i18n::tr("Notepad")
        )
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

    /// Text revision: changes on every edit (and differs between documents), never repeats.
    pub fn rev(&self) -> u64 {
        self.rev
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
        for line in &self.lines[(a.line + 1)..b.line] {
            out.push('\n');
            out.push_str(line);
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
        self.rev = next_rev();
        let ba = char_to_byte(&self.lines[a.line], a.col);
        let bb = char_to_byte(&self.lines[b.line], b.col);
        let norm = replacement.replace("\r\n", "\n").replace('\r', "\n");
        let parts: Vec<&str> = norm.split('\n').collect();
        if parts.len() == 1 && a.line == b.line {
            // Edit inside one line in place: typing into a multi-megabyte line must not copy it
            // three times (prefix, suffix, merged) on every key.
            self.lines[a.line].replace_range(ba..bb, parts[0]);
            return Pos::new(a.line, a.col + parts[0].chars().count());
        }
        let suffix = self.lines[b.line].split_off(bb);
        self.lines.drain(a.line + 1..=b.line);
        let first = &mut self.lines[a.line];
        first.truncate(ba);
        first.push_str(parts[0]);
        if parts.len() == 1 {
            first.push_str(&suffix);
            return Pos::new(a.line, a.col + parts[0].chars().count());
        }
        let last_part = parts[parts.len() - 1];
        let end_col = last_part.chars().count();
        let mut new_lines = Vec::with_capacity(parts.len() - 1);
        for mid in &parts[1..parts.len() - 1] {
            new_lines.push((*mid).to_string());
        }
        let mut last = String::with_capacity(last_part.len() + suffix.len());
        last.push_str(last_part);
        last.push_str(&suffix);
        new_lines.push(last);
        let end_line = a.line + parts.len() - 1;
        self.lines.splice(a.line + 1..a.line + 1, new_lines);
        Pos::new(end_line, end_col)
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

    // Word motions walk the line from the caret's byte offset instead of collecting it into a
    // `Vec<char>`: on a multi-megabyte line that vector alone was 4 bytes per character.
    pub fn word_left(&self, p: Pos) -> Pos {
        if p.col == 0 {
            return if p.line > 0 {
                Pos::new(p.line - 1, self.line_char_len(p.line - 1))
            } else {
                p
            };
        }
        let p = self.clamp_pos(p);
        let line = &self.lines[p.line];
        let mut c = p.col;
        let mut it = line[..char_to_byte(line, c)].chars().rev().peekable();
        while it.next_if(|ch| ch.is_whitespace()).is_some() {
            c -= 1;
        }
        let Some(&first) = it.peek() else {
            return Pos::new(p.line, 0);
        };
        let cls = Self::char_class(first);
        while it.next_if(|&ch| Self::char_class(ch) == cls).is_some() {
            c -= 1;
        }
        Pos::new(p.line, c)
    }

    pub fn word_right(&self, p: Pos) -> Pos {
        let p = self.clamp_pos(p);
        let line = &self.lines[p.line];
        let mut it = line[char_to_byte(line, p.col)..].chars().peekable();
        let Some(&first) = it.peek() else {
            return if p.line + 1 < self.lines.len() {
                Pos::new(p.line + 1, 0)
            } else {
                p
            };
        };
        let mut c = p.col;
        let cls = Self::char_class(first);
        if cls != 0 {
            while it.next_if(|&ch| Self::char_class(ch) == cls).is_some() {
                c += 1;
            }
        }
        while it.next_if(|ch| ch.is_whitespace()).is_some() {
            c += 1;
        }
        Pos::new(p.line, c)
    }

    /// Double-click word selection matching `editor.py::word_at`.
    pub fn word_at(&self, p: Pos) -> (Pos, Pos) {
        let p = self.clamp_pos(p);
        let line = &self.lines[p.line];
        if line.is_empty() {
            return (p, p);
        }
        let b = char_to_byte(line, p.col);
        let at = line[b..].chars().next();
        let before = line[..b].chars().next_back();
        // Start on the character before the caret at the end of the line, or when the caret
        // sits on whitespace right after a word.
        let (i, ib) = match (at, before) {
            (Some(ch), Some(pr)) if Self::char_class(ch) == 0 && Self::char_class(pr) != 0 => {
                (p.col - 1, b - pr.len_utf8())
            }
            (None, Some(pr)) => (p.col - 1, b - pr.len_utf8()),
            _ => (p.col, b),
        };
        let Some(ich) = line[ib..].chars().next() else {
            return (p, p);
        };
        let cls = Self::char_class(ich);
        let a = i - line[..ib]
            .chars()
            .rev()
            .take_while(|&ch| Self::char_class(ch) == cls)
            .count();
        let e = i + line[ib..]
            .chars()
            .take_while(|&ch| Self::char_class(ch) == cls)
            .count();
        (Pos::new(p.line, a), Pos::new(p.line, e))
    }

    /// Triple-click line selection (selects entire line).
    pub fn line_range(&self, line: usize) -> (Pos, Pos) {
        let l = line.min(self.lines.len().saturating_sub(1));
        (Pos::new(l, 0), Pos::new(l, self.line_char_len(l)))
    }

    // ---- Find & Replace ------------------------------------------------------------------------

    #[cfg(test)]
    pub fn find_matches_in_line(&self, line_idx: usize, query: &str, match_case: bool) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        self.for_each_match_in_line(line_idx, query, match_case, |c0, c1| {
            out.push((c0, c1));
            true
        });
        out
    }

    /// Visit the non-overlapping matches of `query` on one line left to right as char columns
    /// `(start, end)`, until `f` returns `false`. Streams the line: no per-character buffers, and
    /// the column of each hit is counted on from the previous hit, so a megabyte line full of
    /// hits stays linear.
    pub fn for_each_match_in_line(
        &self,
        line_idx: usize,
        query: &str,
        match_case: bool,
        mut f: impl FnMut(usize, usize) -> bool,
    ) {
        if query.is_empty() || line_idx >= self.lines.len() {
            return;
        }
        let line = self.lines[line_idx].as_str();
        let q_chars = query.chars().count();
        if match_case {
            let mut from_b = 0usize;
            let mut from_c = 0usize;
            while let Some(rel) = line[from_b..].find(query) {
                let bpos = from_b + rel;
                let cpos = from_c + line[from_b..bpos].chars().count();
                if !f(cpos, cpos + q_chars) {
                    return;
                }
                from_b = bpos + query.len();
                from_c = cpos + q_chars;
            }
            return;
        }
        // Case-insensitive: the `q_chars` characters starting at a column, each lowercased, must
        // spell the lowercased query (exact 1:1 folding for Latin and Ukrainian Cyrillic). Only
        // columns whose character folds to the query's first letter are tried in full.
        let q_lower = query.to_lowercase();
        let Some(q_first) = q_lower.chars().next() else {
            return;
        };
        // Byte length of the match starting at `rest`, if there is one.
        let match_len = |rest: &str| -> Option<usize> {
            let mut want = q_lower.chars();
            let mut len = 0usize;
            let mut taken = 0usize;
            for ch in rest.chars().take(q_chars) {
                if !ch.to_lowercase().all(|lc| want.next() == Some(lc)) {
                    return None;
                }
                len += ch.len_utf8();
                taken += 1;
            }
            (taken == q_chars && want.next().is_none()).then_some(len)
        };
        let bytes = line.as_bytes();
        let q_ascii = q_lower.is_ascii() && query.is_ascii();
        let mut col = 0usize;
        let mut b = 0usize;
        while b < bytes.len() {
            let byte = bytes[b];
            let (ch, ch_len) = if byte < 0x80 {
                (char::from(byte), 1)
            } else {
                let ch = line[b..].chars().next().unwrap_or('\u{FFFD}');
                (ch, ch.len_utf8())
            };
            let first_ok = if byte < 0x80 {
                q_first.is_ascii() && byte.to_ascii_lowercase() == q_first as u8
            } else {
                ch.to_lowercase().next() == Some(q_first)
            };
            if first_ok {
                // All-ASCII window against an ASCII query: plain byte compare. Anything else
                // (e.g. the Kelvin sign folding to `k`) takes the full folding check.
                let ascii_win = if q_ascii {
                    bytes.get(b..b + q_lower.len()).filter(|w| w.is_ascii())
                } else {
                    None
                };
                let hit = match ascii_win {
                    Some(w) => w.eq_ignore_ascii_case(q_lower.as_bytes()).then_some(w.len()),
                    None => match_len(&line[b..]),
                };
                if let Some(len) = hit {
                    if !f(col, col + q_chars) {
                        return;
                    }
                    b += len;
                    col += q_chars;
                    continue;
                }
            }
            b += ch_len;
            col += 1;
        }
    }

    pub fn count_matches(&self, query: &str, match_case: bool) -> usize {
        if query.is_empty() {
            return 0;
        }
        let mut n = 0usize;
        for l in 0..self.lines.len() {
            self.for_each_match_in_line(l, query, match_case, |_, _| {
                n += 1;
                true
            });
        }
        n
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
            let mut hit = None;
            if fwd {
                for l in from.line..self.lines.len() {
                    self.for_each_match_in_line(l, query, match_case, |c0, c1| {
                        if l > from.line || c0 >= from.col {
                            hit = Some((Pos::new(l, c0), Pos::new(l, c1)));
                            return false;
                        }
                        true
                    });
                    if hit.is_some() {
                        return hit;
                    }
                }
            } else {
                for l in (0..=from.line.min(self.lines.len().saturating_sub(1))).rev() {
                    // Hits come left to right: keep the last one that ends before the caret.
                    self.for_each_match_in_line(l, query, match_case, |c0, c1| {
                        if l < from.line || c1 <= from.col {
                            hit = Some((Pos::new(l, c0), Pos::new(l, c1)));
                            return true;
                        }
                        false
                    });
                    if hit.is_some() {
                        return hit;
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
            let s = self.lines[l].as_str();
            // Copy the text between hits with a running (column, byte) cursor: no per-hit
            // rescans from the start of the line.
            let mut last_c = 0usize;
            let mut last_b = 0usize;
            self.for_each_match_in_line(l, query, match_case, |c0, c1| {
                let b0 = last_b + char_to_byte(&s[last_b..], c0 - last_c);
                let b1 = b0 + char_to_byte(&s[b0..], c1 - c0);
                new_full.push_str(&s[last_b..b0]);
                new_full.push_str(repl);
                last_c = c1;
                last_b = b1;
                total += 1;
                true
            });
            new_full.push_str(&s[last_b..]);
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

    pub fn detected_lang(&self) -> SyntaxLang {
        SyntaxLang::detect(self.path.as_deref(), self.lines.first().map(String::as_str))
    }

    pub fn is_explicit_code_file(&self) -> bool {
        SyntaxLang::is_explicit_code_file(
            self.path.as_deref(),
            self.lines.first().map(String::as_str),
        )
    }

    pub fn detected_lang_name(&self) -> &'static str {
        self.detected_lang().display_name()
    }

    /// Pretty-print document as 2-space indented JSON (undoable). Leaves buffer intact on parse error.
    pub fn format_json_in_place(&mut self) -> Result<bool, String> {
        let raw = self.lines.join("\n");
        let pretty = syntax::format_json(&raw)
            .map_err(|e| format!("Invalid JSON (Ln {}, Col {}): {}", e.line, e.column, e.message))?;
        if pretty == raw {
            return Ok(false);
        }
        let prev_cur = self.cur;
        let end = self.doc_end();
        self.break_typing();
        self.replace_range(Pos::new(0, 0), end, &pretty, TypingKind::Other);
        self.break_typing();
        self.set_cursor(prev_cur, false);
        Ok(true)
    }
}

/// Byte offset of char column `col` in `s` (`s.len()` past the end). Counts UTF-8 lead bytes
/// instead of decoding characters, with an ASCII shortcut: carets in a multi-megabyte line are
/// looked up several times per key.
pub fn char_to_byte(s: &str, col: usize) -> usize {
    if col == 0 {
        return 0;
    }
    let bytes = s.as_bytes();
    if col < bytes.len() && bytes[..col].is_ascii() {
        return col;
    }
    let mut seen = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        // Not a continuation byte (0b10xx_xxxx): a character starts here.
        if (b as i8) >= -0x40 {
            if seen == col {
                return i;
            }
            seen += 1;
        }
    }
    s.len()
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
        .as_chunks::<2>().0
        .iter()
        .map(|c| {
            if le {
                u16::from_le_bytes(*c)
            } else {
                u16::from_be_bytes(*c)
            }
        })
        .collect();
    String::from_utf16_lossy(&u16s)
}

fn decode_utf32(bytes: &[u8], le: bool) -> String {
    let mut out = String::with_capacity(bytes.len() / 4);
    for c in bytes.as_chunks::<4>().0 {
        let cp = if le {
            u32::from_le_bytes(*c)
        } else {
            u32::from_be_bytes(*c)
        };
        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
    }
    out
}

fn utf32_strict_ok(bytes: &[u8], le: bool) -> bool {
    let n = bytes.len().min(65536) & !3;
    for c in bytes[..n].as_chunks::<4>().0 {
        let cp = if le {
            u32::from_le_bytes(*c)
        } else {
            u32::from_be_bytes(*c)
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
    for c in sample[..n * 2].as_chunks::<2>().0 {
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
    // Ukrainian prose letter frequencies (per cent) for legacy-encoding detection.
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
        'ґ' => Some(0.05),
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
        && raw.len().is_multiple_of(4)
        && utf32_strict_ok(&raw[4..], true)
    {
        return Encoding::Utf32Le;
    }
    if raw.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        && raw.len().is_multiple_of(4)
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

pub(crate) fn read_regular_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.len() > cap {
        return Err(format!(
            "{}: file exceeds {} MiB limit",
            path.display(),
            cap / (1024 * 1024)
        ));
    }
    let fd = f.as_raw_fd();
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
        }
    }
    let mut raw = Vec::with_capacity(meta.len().min(cap) as usize);
    f.take(cap + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if raw.len() as u64 > cap {
        return Err(format!(
            "{}: file exceeds {} MiB limit",
            path.display(),
            cap / (1024 * 1024)
        ));
    }
    Ok(raw)
}

pub(crate) struct TempGuard(pub(crate) Option<PathBuf>);
impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

pub(crate) fn random_u64() -> u64 {
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let mut buf = [0u8; 8];
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_ne_bytes(buf);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    nanos ^ ((std::process::id() as u64) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

pub(crate) fn create_unique_temp(
    dir: &Path,
    stem: &str,
    ext: &str,
) -> Result<(PathBuf, fs::File), String> {
    let pid = std::process::id();
    let clean_stem: String = stem
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0'))
        .take(48)
        .collect();
    let base = if clean_stem.is_empty() { "doc" } else { &clean_stem };
    for _ in 0..64 {
        let name = format!(".{base}.{pid}.{:016x}.{ext}", random_u64());
        let tmp = dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
        {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp: {e}")),
        }
    }
    Err("create temp: failed to allocate unique filename".to_string())
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("doc");
    // Capture original regular-file permissions so saving ~/.ssh/* never widens 0600 -> 0664.
    let orig_mode = fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| m.permissions().mode() & 0o7777);

    let (tmp, mut f) = create_unique_temp(parent, fname, "nptmp")?;
    let mut guard = TempGuard(Some(tmp.clone()));
    f.write_all(data).map_err(|e| format!("write: {e}"))?;
    f.sync_all().map_err(|e| format!("fsync: {e}"))?;
    if let Some(mode) = orig_mode {
        f.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| format!("preserve permissions: {e}"))?;
    }
    drop(f);
    fs::rename(&tmp, path).map_err(|e| format!("rename: {e}"))?;
    guard.0 = None;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 8 MiB with no newline and a few words in the middle.
    fn huge_line() -> String {
        let half = "A".repeat(4 * 1024 * 1024);
        format!("{half} Київ word\tend {half}")
    }

    #[test]
    fn multi_megabyte_line_edits_finds_and_saves_losslessly() {
        let text = huge_line();
        let n = text.chars().count();
        let mid = 4 * 1024 * 1024;
        let mut doc = Document::from_str(&text, None);
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(doc.line_char_len(0), n);

        // Word motions and double-click around the middle words.
        assert_eq!(doc.word_right(Pos::new(0, mid + 1)), Pos::new(0, mid + 6));
        assert_eq!(doc.word_left(Pos::new(0, mid + 6)), Pos::new(0, mid + 1));
        assert_eq!(doc.word_at(Pos::new(0, mid + 3)), (Pos::new(0, mid + 1), Pos::new(0, mid + 5)));
        assert_eq!(doc.word_at(Pos::new(0, mid + 5)), (Pos::new(0, mid + 1), Pos::new(0, mid + 5)));
        assert_eq!(doc.word_left(Pos::new(0, mid)), Pos::new(0, 0));
        assert_eq!(doc.word_right(Pos::new(0, n)), Pos::new(0, n));
        assert_eq!(doc.word_at(Pos::new(0, n)), (Pos::new(0, n - mid), Pos::new(0, n)));

        // Find streams the line: counts, forward/backward hits, case folding.
        assert_eq!(doc.count_matches("київ", false), 1);
        assert_eq!(doc.count_matches("київ", true), 0);
        assert_eq!(doc.count_matches("AAAA", true), 2 * (mid / 4));
        let hit = doc.find("WORD", false, true, false, Some(Pos::new(0, 0)));
        assert_eq!(hit, Some((Pos::new(0, mid + 6), Pos::new(0, mid + 10))));
        let back = doc.find("Київ", true, false, false, Some(Pos::new(0, n)));
        assert_eq!(back, Some((Pos::new(0, mid + 1), Pos::new(0, mid + 5))));
        assert_eq!(doc.find("AAA", true, false, false, Some(Pos::new(0, 5))), Some((Pos::new(0, 0), Pos::new(0, 3))));

        // Typing in the middle edits in place and undoes back to the original text.
        doc.set_cursor(Pos::new(0, mid), false);
        doc.insert_text("xyz", TypingKind::Type);
        assert_eq!(doc.cur, Pos::new(0, mid + 3));
        assert_eq!(doc.line_char_len(0), n + 3);
        assert!(doc.undo());
        assert_eq!(doc.lines[0], text);
        assert!(doc.redo());
        assert!(doc.undo());

        // Replace All across the huge line, then undo.
        assert_eq!(doc.replace_all("word", "W", false), 1);
        assert_eq!(doc.line_char_len(0), n - 3);
        assert!(doc.undo());
        assert_eq!(doc.lines[0], text);

        // Save round trip is byte-exact.
        let dir = std::env::temp_dir().join(format!("nfua-np-longline-ut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("long.txt");
        doc.save_to(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
        let again = Document::load_file(&path, Eol::Lf).unwrap();
        assert_eq!(again.lines, vec![text]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn char_to_byte_matches_char_indices() {
        for s in ["", "abc", "Київ є ґ", "a\tб🙂c", "🙂🙂x"] {
            let n = s.chars().count();
            for col in 0..=n + 2 {
                let want = s.char_indices().nth(col).map_or(s.len(), |(b, _)| b);
                assert_eq!(char_to_byte(s, col), want, "{s:?} {col}");
            }
        }
    }

    #[test]
    fn multi_line_replacements_keep_the_text_around_them() {
        let mut doc = Document::from_str("one two\nthree four\nfive", None);
        doc.select(Pos::new(0, 4), Pos::new(2, 2));
        doc.insert_text("A\nB\nC", TypingKind::Other);
        assert_eq!(doc.lines, vec!["one A", "B", "Cve"]);
        assert_eq!(doc.cur, Pos::new(2, 1));
        doc.select(Pos::new(0, 3), Pos::new(2, 1));
        doc.insert_text("-", TypingKind::Other);
        assert_eq!(doc.lines, vec!["one-ve"]);
        doc.set_cursor(Pos::new(0, 3), false);
        doc.insert_text("\n", TypingKind::Other);
        assert_eq!(doc.lines, vec!["one", "-ve"]);
        assert!(doc.undo() && doc.undo() && doc.undo());
        assert_eq!(doc.lines, vec!["one two", "three four", "five"]);
        assert_eq!(doc.find_matches_in_line(1, "E", false), vec![(3, 4), (4, 5)]);
        // Case folding beyond ASCII: Cyrillic, and the Kelvin sign folding to an ASCII `k`.
        let doc = Document::from_str("ҐРУНТ ґрунт \u{212A}ey key KEY", None);
        assert_eq!(doc.find_matches_in_line(0, "ґрунт", false), vec![(0, 5), (6, 11)]);
        assert_eq!(doc.find_matches_in_line(0, "key", false), vec![(12, 15), (16, 19), (20, 23)]);
        assert_eq!(doc.find_matches_in_line(0, "key", true), vec![(16, 19)]);
    }
}
