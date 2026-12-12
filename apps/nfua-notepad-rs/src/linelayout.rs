//! Column ↔ pixel layout of editor lines that stays bounded on very long lines.
//!
//! A line's x positions are never materialized as one `Vec` per character. Callers ask for the
//! x of a column, the column under an x, or a [`ColSpan`] covering just the columns they draw.
//! Lines longer than [`LONG_LINE_BYTES`] get a [`LineIndex`]: one `(byte, x)` checkpoint every
//! [`CHECKPOINT_STRIDE`] characters (plus their wrapped rows), built once per text revision.
//! Any lookup then walks at most one stride plus the span asked for, so a 30 MiB single-line
//! file costs a few hundred KiB of layout instead of gigabytes.

use crate::doc::Document;
use crate::fonts::{EditorFont, MetricsKey};

/// Lines longer than this (in bytes) are indexed and cached; shorter lines are walked directly.
pub const LONG_LINE_BYTES: usize = 4096;
/// Characters between two checkpoints of a [`LineIndex`].
pub const CHECKPOINT_STRIDE: usize = 1024;
/// Most long lines whose index is kept at once (least recently used goes first).
const CACHE_LINES: usize = 64;
const TAB_STOP_SPACES: i32 = 8;
/// Wrap widths remembered per long line.
const WRAP_WIDTHS: usize = 2;

/// x positions of the consecutive columns `first..=last` of one line, relative to the line start
/// (tabs expanded to 8-space stops), with the byte offset of every column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColSpan {
    first: usize,
    xs: Vec<i32>,
    bytes: Vec<usize>,
}

impl ColSpan {
    pub fn first(&self) -> usize {
        self.first
    }

    pub fn last(&self) -> usize {
        self.first + self.xs.len().saturating_sub(1)
    }

    pub fn contains(&self, col: usize) -> bool {
        !self.xs.is_empty() && col >= self.first && col <= self.last()
    }

    fn slot(&self, col: usize) -> usize {
        col.saturating_sub(self.first).min(self.xs.len().saturating_sub(1))
    }

    /// x of `col`, clamped into the span (so a range reaching past the span ends at its edge).
    pub fn x(&self, col: usize) -> i32 {
        self.xs.get(self.slot(col)).copied().unwrap_or(0)
    }

    /// x of `col` only when the span covers it.
    pub fn exact_x(&self, col: usize) -> Option<i32> {
        self.contains(col).then(|| self.x(col))
    }

    /// Byte offset of `col`, clamped into the span.
    pub fn byte(&self, col: usize) -> usize {
        self.bytes.get(self.slot(col)).copied().unwrap_or(0)
    }

    /// Intersection of columns `a..b` with the span, if not empty.
    pub fn clip(&self, a: usize, b: usize) -> Option<(usize, usize)> {
        let a = a.max(self.first);
        let b = b.min(self.last());
        (a < b).then_some((a, b))
    }
}

/// Checkpoints of one long line for one revision and font.
#[derive(Debug)]
struct LineIndex {
    key: IndexKey,
    char_len: usize,
    width: i32,
    /// `(byte, x)` of column `k * CHECKPOINT_STRIDE`.
    checkpoints: Vec<(usize, i32)>,
    /// Wrapped rows `(col_start, col_end)` and their widest row, per wrap width. Two widths:
    /// a frame may wrap once without and once with the vertical scrollbar.
    wrap: Vec<WrapRows>,
}

/// `(wrap width, rows as (col_start, col_end), widest row)`.
type WrapRows = (i32, Vec<(usize, usize)>, i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexKey {
    rev: u64,
    line: usize,
    ptr: usize,
    len: usize,
    metrics: MetricsKey,
}

/// Small LRU of [`LineIndex`]es, owned by the editor font.
#[derive(Debug, Default)]
pub struct LineCache {
    entries: Vec<LineIndex>,
}

impl LineCache {
    /// Number of lines indexed and total checkpoints / wrapped rows held.
    #[cfg(test)]
    pub fn footprint(&self) -> (usize, usize, usize) {
        let cps = self.entries.iter().map(|e| e.checkpoints.len()).sum();
        let rows = self
            .entries
            .iter()
            .flat_map(|e| e.wrap.iter().map(|w| w.1.len()))
            .sum();
        (self.entries.len(), cps, rows)
    }
}

/// One line of a document plus the font size it is laid out at.
#[derive(Clone, Copy)]
pub struct LineRef<'a> {
    pub text: &'a str,
    rev: u64,
    line: usize,
    phys_px: u32,
}

impl<'a> LineRef<'a> {
    pub fn new(doc: &'a Document, line: usize, lpx: f32, scale: f32) -> Self {
        Self {
            text: doc.lines.get(line).map_or("", String::as_str),
            rev: doc.rev(),
            line,
            phys_px: EditorFont::phys_px(lpx, scale),
        }
    }

    fn is_long(&self) -> bool {
        self.text.len() > LONG_LINE_BYTES
    }
}

/// Pen advance rules for one font size: tab stops every 8 spaces, ASCII advances from a local
/// table, everything else from the font's advance cache.
struct Meter {
    phys_px: u32,
    tab_w: i32,
    ascii: [i32; 128],
}

impl Meter {
    fn new(font: &mut EditorFont, phys_px: u32) -> Self {
        let mut ascii = [0i32; 128];
        for (b, slot) in ascii.iter_mut().enumerate() {
            *slot = font.advance(char::from(b as u8), phys_px);
        }
        Self {
            phys_px,
            tab_w: ascii[usize::from(b' ')].max(1) * TAB_STOP_SPACES,
            ascii,
        }
    }

    /// Pen x after drawing `ch` at `x`.
    #[inline(always)]
    fn step(&self, font: &mut EditorFont, x: i32, ch: char) -> i32 {
        if ch == '\t' {
            (x / self.tab_w).saturating_add(1).saturating_mul(self.tab_w)
        } else if ch.is_ascii() {
            x.saturating_add(self.ascii[ch as usize])
        } else {
            x.saturating_add(font.advance(ch, self.phys_px))
        }
    }
}

/// `str::chars` with an inlined ASCII fast path: layout walks millions of characters.
#[derive(Clone)]
struct FastChars<'a> {
    text: &'a str,
    i: usize,
}

fn fast_chars(text: &str) -> FastChars<'_> {
    FastChars { text, i: 0 }
}

impl Iterator for FastChars<'_> {
    type Item = char;

    #[inline(always)]
    fn next(&mut self) -> Option<char> {
        let b = *self.text.as_bytes().get(self.i)?;
        if b < 0x80 {
            self.i += 1;
            return Some(char::from(b));
        }
        let ch = self.text[self.i..].chars().next()?;
        self.i += ch.len_utf8();
        Some(ch)
    }
}

/// Position of the walk at a column boundary.
#[derive(Debug, Clone, Copy)]
struct Cursor {
    col: usize,
    byte: usize,
    x: i32,
}

fn with_index<R>(font: &mut EditorFont, l: &LineRef, f: impl FnOnce(&mut EditorFont, &mut LineIndex) -> R) -> R {
    let key = IndexKey {
        rev: l.rev,
        line: l.line,
        ptr: l.text.as_ptr() as usize,
        len: l.text.len(),
        metrics: font.metrics_key(l.phys_px),
    };
    let mut cache = std::mem::take(&mut font.line_cache);
    let pos = match cache.entries.iter().position(|e| e.key == key) {
        Some(p) => p,
        None => {
            // An edit makes every entry of the previous revision unreachable: drop them now
            // instead of letting them age out.
            cache.entries.retain(|e| e.key.rev == key.rev);
            if cache.entries.len() >= CACHE_LINES {
                cache.entries.remove(0);
            }
            let idx = build_index(font, l, key);
            cache.entries.push(idx);
            cache.entries.len() - 1
        }
    };
    let mut entry = cache.entries.remove(pos);
    let out = f(font, &mut entry);
    cache.entries.push(entry);
    font.line_cache = cache;
    out
}

fn build_index(font: &mut EditorFont, l: &LineRef, key: IndexKey) -> LineIndex {
    let m = Meter::new(font, l.phys_px);
    let mut checkpoints = Vec::with_capacity(l.text.len() / CHECKPOINT_STRIDE + 2);
    let mut x = 0i32;
    let mut col = 0usize;
    let mut it = fast_chars(l.text);
    loop {
        let b = it.i;
        let Some(ch) = it.next() else { break };
        if col.is_multiple_of(CHECKPOINT_STRIDE) {
            checkpoints.push((b, x));
        }
        x = m.step(font, x, ch);
        col += 1;
    }
    if col.is_multiple_of(CHECKPOINT_STRIDE) {
        checkpoints.push((l.text.len(), x));
    }
    LineIndex {
        key,
        char_len: col,
        width: x,
        checkpoints,
        wrap: Vec::new(),
    }
}

/// Walk cursor at column `col` (clamped to the line end), starting from the nearest checkpoint.
fn seek_col(font: &mut EditorFont, l: &LineRef, col: usize) -> Cursor {
    let start = if l.is_long() {
        with_index(font, l, |_, idx| {
            let k = (col / CHECKPOINT_STRIDE).min(idx.checkpoints.len() - 1);
            let (byte, x) = idx.checkpoints[k];
            Cursor { col: k * CHECKPOINT_STRIDE, byte, x }
        })
    } else {
        Cursor { col: 0, byte: 0, x: 0 }
    };
    walk_to_col(font, l, start, col)
}

fn walk_to_col(font: &mut EditorFont, l: &LineRef, mut c: Cursor, col: usize) -> Cursor {
    let m = Meter::new(font, l.phys_px);
    for ch in fast_chars(&l.text[c.byte..]) {
        if c.col >= col {
            break;
        }
        c.x = m.step(font, c.x, ch);
        c.byte += ch.len_utf8();
        c.col += 1;
    }
    c
}

/// Walk cursor at the last checkpoint whose x is `<= x` (column 0 for short lines).
fn seek_x(font: &mut EditorFont, l: &LineRef, x: i32) -> Cursor {
    if !l.is_long() {
        return Cursor { col: 0, byte: 0, x: 0 };
    }
    with_index(font, l, |_, idx| {
        let k = idx.checkpoints.partition_point(|&(_, cx)| cx <= x).saturating_sub(1);
        let (byte, cx) = idx.checkpoints[k];
        Cursor { col: k * CHECKPOINT_STRIDE, byte, x: cx }
    })
}

/// Number of characters on the line.
pub fn char_len(font: &mut EditorFont, l: &LineRef) -> usize {
    if l.is_long() {
        with_index(font, l, |_, idx| idx.char_len)
    } else {
        l.text.chars().count()
    }
}

/// Pixel width of the whole line.
pub fn line_width(font: &mut EditorFont, l: &LineRef) -> i32 {
    if l.is_long() {
        return with_index(font, l, |_, idx| idx.width);
    }
    let m = Meter::new(font, l.phys_px);
    fast_chars(l.text).fold(0, |x, ch| m.step(font, x, ch))
}

/// x of column `col` (clamped to the line end).
pub fn col_x(font: &mut EditorFont, l: &LineRef, col: usize) -> i32 {
    seek_col(font, l, col).x
}

/// Column in `c0..=c1` whose boundary is nearest to the line-relative `x`: the first `c` with
/// `x` left of the middle of character `c`, else `c1` (click and Up/Down caret placement).
pub fn col_at_x(font: &mut EditorFont, l: &LineRef, c0: usize, c1: usize, x: i32) -> usize {
    let mut c = seek_x(font, l, x);
    if c.col < c0 {
        c = walk_to_col(font, l, c, c0);
    }
    if c.col < c0 {
        // `c0` lies past the end of the line.
        return c.col.min(c1);
    }
    let m = Meter::new(font, l.phys_px);
    for ch in fast_chars(&l.text[c.byte..]) {
        if c.col >= c1 {
            break;
        }
        let nx = m.step(font, c.x, ch);
        if x < (c.x + nx) / 2 {
            return c.col;
        }
        c.x = nx;
        c.col += 1;
    }
    c1.min(c.col.max(c0))
}

/// Columns `lo..=hi` (clamped to the line) as a [`ColSpan`].
pub fn span(font: &mut EditorFont, l: &LineRef, lo: usize, hi: usize) -> ColSpan {
    let start = seek_col(font, l, lo.min(hi));
    span_from(font, l, start, hi)
}

fn span_from(font: &mut EditorFont, l: &LineRef, mut c: Cursor, hi: usize) -> ColSpan {
    let m = Meter::new(font, l.phys_px);
    let mut out = ColSpan {
        first: c.col,
        xs: Vec::with_capacity(hi.saturating_sub(c.col).min(1 << 16) + 1),
        bytes: Vec::with_capacity(hi.saturating_sub(c.col).min(1 << 16) + 1),
    };
    let mut it = fast_chars(&l.text[c.byte..]);
    loop {
        out.xs.push(c.x);
        out.bytes.push(c.byte);
        if c.col >= hi {
            break;
        }
        let Some(ch) = it.next() else { break };
        c.x = m.step(font, c.x, ch);
        c.byte += ch.len_utf8();
        c.col += 1;
    }
    out
}

/// The part of columns `c0..=c1` that lands in the line-relative pixel range `lo_x..hi_x`, with
/// one extra column each side, so drawing a row only lays out what is on screen.
pub fn visible_span(
    font: &mut EditorFont,
    l: &LineRef,
    c0: usize,
    c1: usize,
    lo_x: i32,
    hi_x: i32,
) -> ColSpan {
    let mut c = seek_x(font, l, lo_x);
    if c.col < c0 {
        c = walk_to_col(font, l, c, c0);
    }
    let c1 = c1.max(c0);
    if c.col >= c1 {
        return span(font, l, c1, c1);
    }
    // Last column at or left of `lo_x`.
    let m = Meter::new(font, l.phys_px);
    let mut it = fast_chars(&l.text[c.byte..]);
    let mut start = c;
    while c.col < c1 {
        let Some(ch) = it.next() else { break };
        let nx = m.step(font, c.x, ch);
        if nx > lo_x {
            break;
        }
        c.x = nx;
        c.byte += ch.len_utf8();
        c.col += 1;
        start = c;
    }
    // First column at or right of `hi_x`.
    let mut end = start;
    let mut it = fast_chars(&l.text[end.byte..]);
    while end.col < c1 && end.x < hi_x {
        let Some(ch) = it.next() else { break };
        end.x = m.step(font, end.x, ch);
        end.byte += ch.len_utf8();
        end.col += 1;
    }
    span_from(font, l, start, end.col.min(c1))
}

/// Break the line into rows no wider than `wrap_w` (at the last whitespace that fits, else at
/// the last character that fits; a row holds at least one character). Calls `row(start, end)`
/// per row and returns the widest row.
fn wrap_rows_with(
    font: &mut EditorFont,
    l: &LineRef,
    wrap_w: i32,
    mut row: impl FnMut(usize, usize),
) -> i32 {
    let m = Meter::new(font, l.phys_px);
    let text = l.text;
    let mut max_w = 0i32;
    let mut start = Cursor { col: 0, byte: 0, x: 0 };
    if text.is_empty() {
        row(0, 0);
        return 0;
    }
    while start.byte < text.len() {
        let mut c = start;
        let mut last_space: Option<Cursor> = None;
        let mut broke = false;
        for ch in fast_chars(&text[start.byte..]) {
            let nx = m.step(font, c.x, ch);
            if nx - start.x > wrap_w && c.col > start.col {
                broke = true;
                break;
            }
            c.x = nx;
            c.byte += ch.len_utf8();
            c.col += 1;
            if ch.is_whitespace() {
                last_space = Some(c);
            }
        }
        let end = if broke { last_space.unwrap_or(c) } else { c };
        max_w = max_w.max(end.x - start.x);
        row(start.col, end.col);
        start = end;
    }
    max_w
}

/// Wrapped rows of the line as `(col_start, col_end)` pairs plus the widest row.
pub fn wrap_rows(
    font: &mut EditorFont,
    l: &LineRef,
    wrap_w: i32,
    mut row: impl FnMut(usize, usize),
) -> i32 {
    if !l.is_long() {
        return wrap_rows_with(font, l, wrap_w, row);
    }
    with_index(font, l, |font, idx| {
        let slot = match idx.wrap.iter().position(|w| w.0 == wrap_w) {
            Some(p) => p,
            None => {
                let mut rows = Vec::new();
                let max_w = wrap_rows_with(font, l, wrap_w, |a, b| rows.push((a, b)));
                rows.shrink_to_fit();
                if idx.wrap.len() >= WRAP_WIDTHS {
                    idx.wrap.remove(0);
                }
                idx.wrap.push((wrap_w, rows, max_w));
                idx.wrap.len() - 1
            }
        };
        let (_, rows, max_w) = &idx.wrap[slot];
        for &(a, b) in rows {
            row(a, b);
        }
        *max_w
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::text::TextMode;

    const LPX: f32 = 14.0;
    const SCALE: f32 = 2.0;

    /// The x of every column the straightforward way (what the editor used to build per line).
    fn reference_xs(font: &mut EditorFont, line: &str) -> Vec<i32> {
        let px = EditorFont::phys_px(LPX, SCALE);
        let tab_w = font.advance(' ', px).max(1) * 8;
        let mut xs = vec![0];
        let mut x = 0;
        for ch in line.chars() {
            x = if ch == '\t' { (x / tab_w + 1) * tab_w } else { x + font.advance(ch, px) };
            xs.push(x);
        }
        xs
    }

    /// The editor's original wrap loop over a full `xs` vector.
    fn reference_wrap(line: &str, xs: &[i32], wrap_w: i32) -> Vec<(usize, usize)> {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            return vec![(0, 0)];
        }
        let mut rows = Vec::new();
        let mut start = 0usize;
        while start < chars.len() {
            let base_x = xs[start];
            let mut end = start + 1;
            let mut last_space = None;
            while end <= chars.len() {
                if xs[end] - base_x > wrap_w && end > start + 1 {
                    break;
                }
                if chars[end - 1].is_whitespace() {
                    last_space = Some(end);
                }
                end += 1;
            }
            let brk = if end > chars.len() { chars.len() } else { last_space.unwrap_or(end - 1) };
            rows.push((start, brk));
            start = brk;
        }
        rows
    }

    fn reference_col_at_x(xs: &[i32], c0: usize, c1: usize, x: i32) -> usize {
        (c0..c1).find(|&c| x < (xs[c] + xs[c + 1]) / 2).unwrap_or(c1)
    }

    fn mixed_line(words: usize) -> String {
        let pool = ["alpha", "Київ", "\t", "є", "word_", "1234567", "  ", "ґрунт", "x"];
        (0..words).map(|i| pool[(i * 7 + i / 3) % pool.len()]).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn long_and_short_lines_lay_out_exactly_like_the_full_walk() {
        let Some(mut font) = EditorFont::new(None, "Regular", TextMode::HardPixel) else {
            return;
        };
        for words in [3usize, 40, 2_500] {
            let text = mixed_line(words);
            let doc = Document::from_str(&text, None);
            let l = LineRef::new(&doc, 0, LPX, SCALE);
            assert_eq!(l.is_long(), text.len() > LONG_LINE_BYTES);
            let xs = reference_xs(&mut font, &text);
            let n = xs.len() - 1;
            assert_eq!(char_len(&mut font, &l), n);
            assert_eq!(line_width(&mut font, &l), xs[n]);
            let step = (n / 97).max(1);
            for col in (0..=n).step_by(step).chain([n, n + 5]) {
                assert_eq!(col_x(&mut font, &l, col), xs[col.min(n)], "col {col}");
            }
            for (c0, c1) in [(0, n), (n / 3, n / 2), (n / 2, n)] {
                for x in (0..xs[n] + 40).step_by((xs[n] as usize / 61).max(1)) {
                    assert_eq!(
                        col_at_x(&mut font, &l, c0, c1, x),
                        reference_col_at_x(&xs, c0, c1, x),
                        "c0={c0} c1={c1} x={x}"
                    );
                }
            }
            let sp = span(&mut font, &l, n / 4, n / 4 + 50);
            for col in sp.first()..=sp.last() {
                assert_eq!(sp.x(col), xs[col]);
                assert_eq!(&text[sp.byte(col)..].chars().next(), &text.chars().nth(col));
            }
            for wrap_w in [64, 300, 1500] {
                let mut rows = Vec::new();
                let max_w = wrap_rows(&mut font, &l, wrap_w, |a, b| rows.push((a, b)));
                let want = reference_wrap(&text, &xs, wrap_w);
                assert_eq!(rows, want, "wrap {wrap_w}");
                let want_w = want.iter().map(|&(a, b)| xs[b] - xs[a]).max().unwrap_or(0);
                assert_eq!(max_w, want_w);
            }
        }
    }

    #[test]
    fn multi_megabyte_line_keeps_layout_bounded_by_the_viewport() {
        let Some(mut font) = EditorFont::new(None, "Regular", TextMode::HardPixel) else {
            return;
        };
        let n = 8 * 1024 * 1024;
        let doc = Document::from_str(&"A".repeat(n), None);
        let l = LineRef::new(&doc, 0, LPX, SCALE);
        let adv = font.advance('A', EditorFont::phys_px(LPX, SCALE));
        assert!(adv > 0);

        assert_eq!(char_len(&mut font, &l), n);
        assert_eq!(line_width(&mut font, &l), adv.saturating_mul(n as i32));
        assert_eq!(col_x(&mut font, &l, n), adv * n as i32);
        assert_eq!(col_at_x(&mut font, &l, 0, n, adv * (n as i32 - 10)), n - 10);

        // A 3840 px viewport at the very end of the line lays out ~a screenful of columns.
        let view = 3840;
        let lo = adv * n as i32 - view;
        let sp = visible_span(&mut font, &l, 0, n, lo, lo + view);
        assert_eq!(sp.last(), n);
        assert!(sp.x(sp.first()) <= lo);
        assert!(sp.last() - sp.first() <= (view / adv) as usize + 2, "{}", sp.last() - sp.first());

        let mut rows = 0usize;
        let mut last_end = 0usize;
        wrap_rows(&mut font, &l, 3200, |a, b| {
            assert_eq!(a, last_end);
            last_end = b;
            rows += 1;
        });
        assert_eq!(last_end, n);
        assert_eq!(rows, n.div_ceil((3200 / adv) as usize));

        // One line indexed: a checkpoint per stride and one wrap, nothing per character.
        let (lines, cps, wrapped) = font.line_cache.footprint();
        assert_eq!(lines, 1);
        assert_eq!(cps, n / CHECKPOINT_STRIDE + 1);
        assert_eq!(wrapped, rows);
    }
}
