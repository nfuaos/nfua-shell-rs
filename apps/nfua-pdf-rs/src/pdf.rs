//! Pure PDF logic without X11 or I/O: tool output parsing, pixel transforms, zoom arithmetic,
//! text search and the rendered-page cache.

/// 100 % zoom means 96 DPI at desktop scale 1.0.
pub const BASE_DPI: f32 = 96.0;
/// Smallest zoom reachable with the zoom buttons and keys.
pub const MIN_ZOOM: f32 = 0.25;
/// Smallest zoom of Fit Width / Fit Page, so a page still fits a small window.
pub const MIN_FIT_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 4.0;
/// Hard ceiling on hits returned by a single document search to avoid OOM/UI stalls.
pub const MAX_MATCHES: usize = 10_000;
/// Maximum characters retained in sanitized PDF titles / window labels.
pub const MAX_TITLE_CHARS: usize = 256;

/// Sanitize an untrusted PDF metadata label: remove C0/C1 control chars and Unicode bidi
/// override / isolate marks, trim surrounding whitespace, and cap length in characters.
pub fn sanitize_pdf_label(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().to_string()
}

/// Largest page raster ever requested (a portrait A4/Letter page at 400 % on a 200 % desktop fits).
pub const MAX_RASTER_PX: f32 = 60_000_000.0;
/// Neighbour pages above this size are not prefetched.
pub const MAX_PREFETCH_PX: f32 = 24_000_000.0;

const ZOOM_STEPS: [f32; 14] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 2.0, 2.5, 3.0, 4.0,
];

// ---------------------------------------------------------------------------
// pdfinfo
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct PdfInfo {
    pub pages: u32,
    pub title: String,
    /// Size of page 1 in points, as displayed (page rotation already applied).
    pub page_w_pt: f32,
    pub page_h_pt: f32,
}

enum PageField {
    Size(f32, f32),
    Rotation(i32),
}

/// Parse `Page size: 612 x 792 pts (letter)`, `Page rot: 90` and the numbered `-f/-l` variants.
fn parse_page_line(line: &str) -> Option<(Option<u32>, PageField)> {
    let (key, val) = line.split_once(':')?;
    let mut words = key.split_whitespace();
    if words.next()? != "Page" {
        return None;
    }
    let mut word = words.next()?;
    let mut page = None;
    if let Ok(n) = word.parse::<u32>() {
        page = Some(n);
        word = words.next()?;
    }
    if words.next().is_some() {
        return None;
    }
    match word {
        "size" => {
            let mut it = val.split_whitespace();
            let w = it.next()?.parse::<f32>().ok()?;
            if it.next()? != "x" {
                return None;
            }
            let h = it.next()?.parse::<f32>().ok()?;
            let sane = |v: f32| v.is_finite() && (1.0..=200_000.0).contains(&v);
            (sane(w) && sane(h)).then_some((page, PageField::Size(w, h)))
        }
        "rot" => Some((page, PageField::Rotation(val.trim().parse().ok()?))),
        _ => None,
    }
}

fn displayed_size(size: (f32, f32), rotation: i32) -> (f32, f32) {
    if rotation.rem_euclid(180) == 90 {
        (size.1, size.0)
    } else {
        size
    }
}

/// Parse the default `pdfinfo FILE` output. Later lines win: the tool prints the free-text
/// document properties first, so a crafted title can never override the real page count.
pub fn parse_pdfinfo(out: &str) -> Option<PdfInfo> {
    let mut title = None;
    let mut pages = None;
    let mut size = None;
    let mut rotation = 0;
    for line in out.lines() {
        if let Some((_, field)) = parse_page_line(line) {
            match field {
                PageField::Size(w, h) => size = Some((w, h)),
                PageField::Rotation(r) => rotation = r,
            }
        } else if let Some(v) = line.strip_prefix("Pages:") {
            if let Ok(n) = v.trim().parse::<u32>() {
                pages = Some(n);
            }
        } else if title.is_none() {
            if let Some(v) = line.strip_prefix("Title:") {
                title = Some(sanitize_pdf_label(v, MAX_TITLE_CHARS));
            }
        }
    }
    let pages = pages.filter(|&n| n > 0)?;
    let (page_w_pt, page_h_pt) = displayed_size(size?, rotation);
    Some(PdfInfo {
        pages,
        title: title.unwrap_or_default(),
        page_w_pt,
        page_h_pt,
    })
}

/// Parse `pdfinfo -f 1 -l N FILE` into one displayed size per page (`fallback` where missing).
pub fn parse_page_sizes(out: &str, pages: u32, fallback: (f32, f32)) -> Vec<(f32, f32)> {
    let mut sizes = vec![fallback; pages as usize];
    let mut rotations = vec![0i32; pages as usize];
    for line in out.lines() {
        let Some((Some(n), field)) = parse_page_line(line) else {
            continue;
        };
        if n == 0 || n > pages {
            continue;
        }
        let idx = (n - 1) as usize;
        match field {
            PageField::Size(w, h) => sizes[idx] = (w, h),
            PageField::Rotation(r) => rotations[idx] = r,
        }
    }
    // The fallback is already a displayed size, and missing pages keep rotation 0.
    sizes
        .into_iter()
        .zip(rotations)
        .map(|(s, r)| displayed_size(s, r))
        .collect()
}

// ---------------------------------------------------------------------------
// Pixels
// ---------------------------------------------------------------------------

/// One rendered page in the window's native BGRA32 layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pixmap {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
    pub inverted: bool,
}

/// Decode a raw binary PPM (`P6`, 8 bits per channel, `#` comments allowed) straight into BGRA.
pub fn parse_ppm_p6(data: &[u8]) -> Option<Pixmap> {
    if !data.starts_with(b"P6") {
        return None;
    }
    let mut pos = 2usize;
    let mut header = [0usize; 3];
    for value in &mut header {
        loop {
            let c = *data.get(pos)?;
            if c == b'#' {
                while *data.get(pos)? != b'\n' {
                    pos += 1;
                }
            } else if c.is_ascii_whitespace() {
                pos += 1;
            } else {
                break;
            }
        }
        let start = pos;
        while data.get(pos).is_some_and(|c| c.is_ascii_digit()) {
            pos += 1;
        }
        *value = std::str::from_utf8(&data[start..pos]).ok()?.parse().ok()?;
    }
    let [w, h, max] = header;
    if w == 0 || h == 0 || max != 255 || !data.get(pos)?.is_ascii_whitespace() {
        return None;
    }
    let rgb_len = w.checked_mul(h)?.checked_mul(3)?;
    let rgb = data.get(pos + 1..)?.get(..rgb_len)?;
    let mut bgra = vec![255u8; rgb_len / 3 * 4];
    for (d, s) in bgra.as_chunks_mut::<4>().0.iter_mut().zip(rgb.as_chunks::<3>().0.iter()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
    }
    Some(Pixmap {
        w: u32::try_from(w).ok()?,
        h: u32::try_from(h).ok()?,
        bgra,
        inverted: false,
    })
}

/// Flip the lightness of every pixel and keep its hue (white paper turns black, red stays red).
/// Applying it twice restores the original exactly, so cached pages toggle in place.
pub fn invert_bgra(buf: &mut [u8]) {
    for p in buf.as_chunks_mut::<4>().0 {
        let hi = i32::from(p[0].max(p[1]).max(p[2]));
        let lo = i32::from(p[0].min(p[1]).min(p[2]));
        let shift = 255 - hi - lo; // keeps every channel inside 0..=255
        for c in &mut p[..3] {
            *c = (i32::from(*c) + shift) as u8;
        }
    }
}

/// Rotate clockwise by `quarters` * 90 degrees.
pub fn rotate_cw(pix: Pixmap, quarters: u8) -> Pixmap {
    let quarters = quarters % 4;
    if quarters == 0 {
        return pix;
    }
    let (w, h) = (pix.w as usize, pix.h as usize);
    let (dw, dh) = if quarters == 2 { (w, h) } else { (h, w) };
    let mut out = vec![255u8; pix.bgra.len()];
    for (i, dst) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (dx, dy) = (i % dw, i / dw);
        let (sx, sy) = match quarters {
            1 => (dy, h - 1 - dx),
            2 => (w - 1 - dx, h - 1 - dy),
            _ => (w - 1 - dy, dx),
        };
        let off = (sy * w + sx) * 4;
        dst.copy_from_slice(&pix.bgra[off..off + 4]);
    }
    Pixmap {
        w: dw as u32,
        h: dh as u32,
        bgra: out,
        inverted: pix.inverted,
    }
}

// ---------------------------------------------------------------------------
// Zoom
// ---------------------------------------------------------------------------

pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(MIN_FIT_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

pub fn dpi_for_zoom(zoom: f32, scale: f32) -> f32 {
    BASE_DPI * scale * clamp_zoom(zoom)
}

pub fn fit_width_zoom(page_w_pt: f32, avail_w_px: i32, scale: f32) -> f32 {
    clamp_zoom(avail_w_px.max(1) as f32 * 72.0 / (page_w_pt.max(1.0) * BASE_DPI * scale))
}

pub fn fit_page_zoom(page_pt: (f32, f32), avail_px: (i32, i32), scale: f32) -> f32 {
    fit_width_zoom(page_pt.0, avail_px.0, scale).min(fit_width_zoom(page_pt.1, avail_px.1, scale))
}

/// Page size in device pixels at `dpi`.
pub fn page_px(page_pt: (f32, f32), dpi: f32) -> (i32, i32) {
    let px = |pt: f32| ((pt * dpi / 72.0).ceil() as i32).max(1);
    (px(page_pt.0), px(page_pt.1))
}

/// The resolution really rendered: `dpi`, lowered only for pages beyond [`MAX_RASTER_PX`].
pub fn raster_dpi(page_pt: (f32, f32), dpi: f32) -> f32 {
    let area = (page_pt.0 * dpi / 72.0) * (page_pt.1 * dpi / 72.0);
    if area > MAX_RASTER_PX {
        dpi * (MAX_RASTER_PX / area).sqrt()
    } else {
        dpi
    }
}

/// Next zoom step above (`dir > 0`) or below the current zoom. Below the smallest step (a
/// page fitted into a tiny window) zooming out keeps the current zoom instead of growing.
pub fn step_zoom(zoom: f32, dir: i32) -> f32 {
    let found = if dir > 0 {
        ZOOM_STEPS.iter().copied().find(|&z| z > zoom + 0.005)
    } else {
        ZOOM_STEPS.iter().rev().copied().find(|&z| z < zoom - 0.005)
    };
    found.unwrap_or(if dir > 0 { MAX_ZOOM } else { zoom.min(MIN_ZOOM) })
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// Lowercase and collapse whitespace, so a phrase still matches across line breaks.
pub fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().flat_map(char::to_lowercase));
    }
    out
}

/// Rectangle in points on the displayed page (page rotation applied, user rotation not):
/// `[x0, y0, x1, y1]` from the top left corner.
pub type PtRect = [f32; 4];

/// The words of one page, folded and joined by single spaces, with the box of every word.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageWords {
    pub text: String,
    /// Byte range of the word inside `text`, and its box.
    pub words: Vec<(usize, usize, PtRect)>,
}

impl PageWords {
    fn push(&mut self, word: &str, rect: PtRect) {
        let folded = fold_text(word);
        if folded.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        let start = self.text.len();
        self.text.push_str(&folded);
        self.words.push((start, self.text.len(), rect));
    }
}

/// One occurrence of the search text: its page and the boxes of the words it covers.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub page: u32,
    pub rects: Vec<PtRect>,
}

fn unescape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.bytes().take(12).position(|b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn attr(tag: &str, name: &str) -> Option<f32> {
    let at = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let len = tag[at..].find('"')?;
    tag[at..at + len].parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Parse `pdftotext -bbox` output: one entry per `<page>`, words in reading order.
pub fn parse_bbox_pages(out: &str) -> Vec<PageWords> {
    let mut pages = Vec::new();
    let mut rest = out;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt..];
        if rest.starts_with("<page ") || rest.starts_with("<page>") {
            pages.push(PageWords::default());
        } else if rest.starts_with("<word ") {
            let Some(gt) = rest.find('>') else { break };
            let tag = &rest[..gt];
            let Some(end) = rest[gt..].find("</word>") else { break };
            let word = unescape_html(&rest[gt + 1..gt + end]);
            let rect = [attr(tag, "xMin"), attr(tag, "yMin"), attr(tag, "xMax"), attr(tag, "yMax")];
            if let (Some(page), [Some(x0), Some(y0), Some(x1), Some(y1)]) = (pages.last_mut(), rect) {
                page.push(&word, [x0, y0, x1, y1]);
            }
            rest = &rest[gt + end..];
        }
        rest = &rest[1..];
    }
    pages
}

/// Every occurrence of `query` (case-insensitive, any whitespace matches any whitespace),
/// bounded by [`MAX_MATCHES`] and cancellable between/within pages. Returns `None` if cancelled.
pub fn search_words_cancellable(
    pages: &[PageWords],
    query: &str,
    mut cancelled: impl FnMut() -> bool,
) -> Option<Vec<Match>> {
    let needle = fold_text(query);
    if needle.is_empty() {
        return Some(Vec::new());
    }
    let mut hits = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        if cancelled() {
            return None;
        }
        for (start, _) in page.text.match_indices(&needle) {
            if hits.len() >= MAX_MATCHES {
                return Some(hits);
            }
            if hits.len() % 256 == 0 && cancelled() {
                return None;
            }
            let end = start + needle.len();
            let first = page.words.partition_point(|(_, e, _)| *e <= start);
            let rects = page.words[first..]
                .iter()
                .take_while(|(s, _, _)| *s < end)
                .map(|(_, _, r)| *r)
                .collect();
            hits.push(Match {
                page: i as u32 + 1,
                rects,
            });
        }
    }
    Some(hits)
}

/// Every occurrence of `query` (case-insensitive, any whitespace matches any whitespace), capped
/// at [`MAX_MATCHES`].
pub fn search_words(pages: &[PageWords], query: &str) -> Vec<Match> {
    search_words_cancellable(pages, query, || false).unwrap_or_default()
}

/// Map a box in points on a `page_pt`-sized page into `0.0..=1.0` page fractions after the
/// user's clockwise rotation by `quarters` * 90 degrees.
pub fn rotate_unit_rect(rect: PtRect, page_pt: (f32, f32), quarters: u8) -> [f32; 4] {
    let (w, h) = (page_pt.0.max(1.0), page_pt.1.max(1.0));
    // Boxes come from an untrusted tool dump: keep them ordered and on the page, so screen
    // coordinates derived from them can never overflow.
    let unit = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    let (ax, bx) = (unit(rect[0] / w), unit(rect[2] / w));
    let (ay, by) = (unit(rect[1] / h), unit(rect[3] / h));
    let [x0, y0, x1, y1] = [ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)];
    match quarters % 4 {
        0 => [x0, y0, x1, y1],
        1 => [1.0 - y1, x0, 1.0 - y0, x1],
        2 => [1.0 - x1, 1.0 - y1, 1.0 - x0, 1.0 - y0],
        _ => [y0, 1.0 - x1, y1, 1.0 - x0],
    }
}

// ---------------------------------------------------------------------------
// Rendered page cache
// ---------------------------------------------------------------------------

struct CachedPage {
    page: u32,
    generation: u64,
    rotation: u8,
    /// Unrotated pixel size the raster was requested at.
    target: (u32, u32),
    pix: Pixmap,
}

/// LRU cache holding one raster per page, bounded by page count and bytes.
///
/// A zoom, rotation or document change starts a new generation. Rasters of older generations
/// are refused on insert. Those already cached only serve as a stretched preview.
pub struct PageCache {
    max_pages: usize,
    /// Hard ceiling: the rasters held never add up to more.
    max_bytes: usize,
    generation: u64,
    /// Least recently used first.
    entries: Vec<CachedPage>,
    /// A current raster of an on-screen page had to go to make room (its page needs a new plan).
    dropped_visible: bool,
}

impl PageCache {
    pub fn new(max_pages: usize, max_bytes: usize) -> Self {
        Self {
            max_pages: max_pages.max(1),
            max_bytes,
            generation: 1,
            entries: Vec::new(),
            dropped_visible: false,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn bump_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// Forget everything (new document).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bump_generation();
    }

    pub fn has_current(&self, page: u32) -> bool {
        self.entries
            .iter()
            .any(|e| e.page == page && e.generation == self.generation)
    }

    /// Store a raster requested at its own (unrotated) pixel size. See [`Self::insert_target`].
    pub fn insert(&mut self, generation: u64, rotation: u8, page: u32, pix: Pixmap, keep: (u32, u32)) -> bool {
        let target = if rotation % 2 == 1 { (pix.h, pix.w) } else { (pix.w, pix.h) };
        self.insert_target(generation, rotation, page, target, pix, keep)
    }

    /// Store a raster that was requested at `target` (unrotated pixels). Returns `false` when it
    /// belongs to an older generation or alone is larger than the byte ceiling.
    ///
    /// `keep` is the inclusive range of pages on screen: those go last, and the page limit grows
    /// to the visible count so a zoomed-out view of many tiny pages always settles (the render
    /// plan stops prefetching once it reaches the page limit).
    /// Over budget, the victim is an older-generation raster first, then the page farthest from
    /// the viewport, then the least recently used one. The byte ceiling is never exceeded: when
    /// only on-screen pages are left, their stale previews go first, then the largest other
    /// on-screen raster (reported by [`Self::take_dropped_visible`]).
    pub fn insert_target(
        &mut self,
        generation: u64,
        rotation: u8,
        page: u32,
        target: (u32, u32),
        pix: Pixmap,
        keep: (u32, u32),
    ) -> bool {
        if generation != self.generation || pix.bgra.len() > self.max_bytes {
            return false;
        }
        self.entries.retain(|e| e.page != page);
        self.entries.push(CachedPage {
            page,
            generation,
            rotation,
            target,
            pix,
        });
        let (first, last) = (keep.0.min(keep.1), keep.0.max(keep.1));
        let distance = |p: u32| first.saturating_sub(p).max(p.saturating_sub(last));
        let max_pages = self.max_pages.max((last - first) as usize + 1);
        let mut bytes = self.bytes();
        while self.entries.len() > max_pages || bytes > self.max_bytes {
            let current = self.generation;
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| distance(e.page) > 0)
                .max_by(|(ia, a), (ib, b)| {
                    let ka = (a.generation != current, distance(a.page));
                    let kb = (b.generation != current, distance(b.page));
                    // Equal keys: the least recently used (lower index) wins.
                    ka.cmp(&kb).then(ib.cmp(ia))
                })
                .map(|(i, _)| i);
            match victim {
                Some(i) => {
                    bytes -= self.entries.remove(i).pix.bgra.len();
                }
                None => break,
            }
        }
        // Still over the ceiling with only on-screen pages left: never keep more than allowed.
        while bytes > self.max_bytes {
            let current = self.generation;
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.page != page)
                .max_by(|(ia, a), (ib, b)| {
                    let ka = (a.generation != current, a.pix.bgra.len());
                    let kb = (b.generation != current, b.pix.bgra.len());
                    ka.cmp(&kb).then(ib.cmp(ia))
                })
                .map(|(i, _)| i);
            let Some(i) = victim else { break };
            let gone = self.entries.remove(i);
            self.dropped_visible |= gone.generation == current;
            bytes -= gone.pix.bgra.len();
        }
        true
    }

    /// Requested size of the current raster of `page`, if there is one.
    pub fn current_target(&self, page: u32) -> Option<(u32, u32)> {
        self.entries
            .iter()
            .find(|e| e.page == page && e.generation == self.generation)
            .map(|e| e.target)
    }

    /// Whether an on-screen raster was dropped to make room since the last call.
    pub fn take_dropped_visible(&mut self) -> bool {
        std::mem::take(&mut self.dropped_visible)
    }

    /// Bytes held by all rasters.
    pub fn bytes_used(&self) -> usize {
        self.bytes()
    }

    /// Best raster for `page` (marked as recently used): `true` if it is exact, `false` for a
    /// preview from an older zoom level with the same rotation.
    pub fn lookup(&mut self, page: u32, rotation: u8) -> Option<(&mut Pixmap, bool)> {
        let idx = self
            .entries
            .iter()
            .position(|e| e.page == page && e.rotation == rotation)?;
        let entry = self.entries.remove(idx);
        let exact = entry.generation == self.generation;
        self.entries.push(entry);
        self.entries.last_mut().map(|e| (&mut e.pix, exact))
    }

    fn bytes(&self) -> usize {
        self.entries.iter().map(|e| e.pix.bgra.len()).sum()
    }
}

// ---------------------------------------------------------------------------
// Continuous multi-page document layout
// ---------------------------------------------------------------------------

/// Vertical position and pixel dimensions of one page in document space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageGeom {
    /// 1-based page number.
    pub page: u32,
    /// Document-space top Y in device pixels (includes top outer margin).
    pub y: i64,
    /// Page width in device pixels.
    pub w: i32,
    /// Page height in device pixels.
    pub h: i32,
}

/// Stacked vertical layout of all pages in a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocLayout {
    pub pages: Vec<PageGeom>,
    /// Total document height in device pixels (including top and bottom outer margins).
    pub total_h: i64,
    /// Width of the widest page in device pixels (excluding horizontal margins).
    pub max_page_w: i32,
    /// Outer margin around the document in device pixels.
    pub margin: i32,
    /// Vertical gap between consecutive pages in device pixels.
    pub gap: i32,
}

impl DocLayout {
    /// Build a continuous stacked vertical layout from each page's `(width, height)` in pixels.
    pub fn build(page_dims: impl IntoIterator<Item = (i32, i32)>, margin: i32, gap: i32) -> Self {
        let margin = margin.max(0);
        let gap = gap.max(0);
        let mut pages = Vec::new();
        let mut y = i64::from(margin);
        let mut max_page_w = 0i32;
        for (i, (w, h)) in page_dims.into_iter().enumerate() {
            let (w, h) = (w.max(1), h.max(1));
            if i > 0 {
                y += i64::from(gap);
            }
            pages.push(PageGeom {
                page: i as u32 + 1,
                y,
                w,
                h,
            });
            y += i64::from(h);
            max_page_w = max_page_w.max(w);
        }
        let total_h = if pages.is_empty() {
            0
        } else {
            y + i64::from(margin)
        };
        Self {
            pages,
            total_h,
            max_page_w,
            margin,
            gap,
        }
    }

    /// Geometry of 1-based `page`.
    pub fn page(&self, page: u32) -> Option<PageGeom> {
        self.pages.get(page.saturating_sub(1) as usize).copied()
    }

    /// Maximum `(scroll_x, scroll_y)` for a viewport of `(vp_w, vp_h)` pixels.
    /// A 1-pixel rounding margin prevents a fitted page from becoming scrollable.
    pub fn max_scroll(&self, vp_w: i32, vp_h: i32) -> (i32, i64) {
        if self.pages.is_empty() {
            return (0, 0);
        }
        let extra_x = self.max_page_w + 2 * self.margin - vp_w;
        let max_x = if extra_x <= 1 { 0 } else { extra_x };
        let extra_y = self.total_h - i64::from(vp_h);
        let max_y = if extra_y <= 1 { 0 } else { extra_y };
        (max_x, max_y)
    }

    /// Document Y that maps to `vp.y`. When the entire document fits inside the viewport,
    /// returns a negative/shifted offset that vertically centres the document stack.
    pub fn effective_scroll_y(&self, scroll_y: i64, vp_h: i32) -> i64 {
        let (_, max_y) = self.max_scroll(1, vp_h);
        if max_y == 0 && !self.pages.is_empty() {
            let m = i64::from(self.margin);
            let content_h = (self.total_h - 2 * m).max(0);
            m - (i64::from(vp_h) - content_h) / 2
        } else {
            scroll_y.clamp(0, max_y)
        }
    }

    /// Screen X of a page of width `page_w`, centred horizontally in the viewport or scroll canvas.
    pub fn page_x(&self, page_w: i32, vp_x: i32, vp_w: i32, scroll_x: i32) -> i32 {
        let (max_x, _) = self.max_scroll(vp_w, 1);
        if max_x == 0 {
            vp_x + (vp_w - page_w) / 2
        } else {
            vp_x + self.margin + (self.max_page_w - page_w) / 2 - scroll_x
        }
    }

    /// Inclusive 1-based `(first, last)` range of pages intersecting the viewport (expanded by `pad` px).
    pub fn visible_range(&self, eff_scroll_y: i64, vp_h: i32, pad: i32) -> Option<(u32, u32)> {
        if self.pages.is_empty() {
            return None;
        }
        let p = i64::from(pad.max(0));
        let top = eff_scroll_y - p;
        let bot = eff_scroll_y + i64::from(vp_h.max(1)) + p;
        let first = self.pages.partition_point(|g| g.y + i64::from(g.h) <= top);
        let end = self.pages.partition_point(|g| g.y < bot);
        (first < end).then_some((first as u32 + 1, end as u32))
    }

    /// 1-based page covering the largest portion of the viewport (tie-broken by proximity to
    /// viewport centre), with clean top/bottom edge snapping.
    pub fn current_page(&self, scroll_y: i64, vp_h: i32) -> u32 {
        if self.pages.is_empty() {
            return 1;
        }
        let (_, max_y) = self.max_scroll(1, vp_h);
        if max_y > 0 {
            if scroll_y <= 0 {
                return 1;
            }
            if scroll_y >= max_y {
                return self.pages.len() as u32;
            }
        }
        let eff = self.effective_scroll_y(scroll_y, vp_h);
        let view_top = eff;
        let view_bot = eff + i64::from(vp_h.max(1));
        let center = view_top + i64::from(vp_h.max(1)) / 2;
        if let Some((first, last)) = self.visible_range(eff, vp_h, 0) {
            let mut best_page = first;
            let mut best_overlap = -1i64;
            let mut best_dist = i64::MAX;
            for p in first..=last {
                let g = self.pages[(p - 1) as usize];
                let overlap = (g.y + i64::from(g.h)).min(view_bot) - g.y.max(view_top);
                let dist = (g.y + i64::from(g.h) / 2 - center).abs();
                if overlap > best_overlap || (overlap == best_overlap && dist < best_dist) {
                    best_overlap = overlap;
                    best_dist = dist;
                    best_page = p;
                }
            }
            return best_page;
        }
        self.anchor_at(center).map_or(1, |(p, _)| p)
    }

    /// Map a document Y coordinate to `(1-based page, relative_y in 0.0..=1.0)` for zoom anchoring.
    pub fn anchor_at(&self, doc_y: i64) -> Option<(u32, f64)> {
        if self.pages.is_empty() {
            return None;
        }
        let idx = self.pages.partition_point(|g| g.y + i64::from(g.h) <= doc_y);
        if idx == 0 {
            let g = self.pages[0];
            let rel = ((doc_y - g.y) as f64 / f64::from(g.h.max(1))).clamp(0.0, 1.0);
            return Some((g.page, rel));
        }
        if idx >= self.pages.len() {
            return Some((self.pages.len() as u32, 1.0));
        }
        let g = self.pages[idx];
        if doc_y >= g.y {
            let rel = ((doc_y - g.y) as f64 / f64::from(g.h.max(1))).clamp(0.0, 1.0);
            Some((g.page, rel))
        } else {
            let prev = self.pages[idx - 1];
            if doc_y - (prev.y + i64::from(prev.h)) <= g.y - doc_y {
                Some((prev.page, 1.0))
            } else {
                Some((g.page, 0.0))
            }
        }
    }

    /// Vertical scroll offset that brings the top of 1-based `page` cleanly into view.
    pub fn page_scroll_y(&self, page: u32, vp_h: i32) -> i64 {
        if page <= 1 || self.pages.is_empty() {
            return 0;
        }
        let (_, max_y) = self.max_scroll(1, vp_h);
        let idx = (page as usize - 1).min(self.pages.len() - 1);
        let g = self.pages[idx];
        (g.y - i64::from(self.gap)).clamp(0, max_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_title_sanitization_caps_len_and_strips_bidi_overrides() {
        let evil = format!("Safe\u{202e}fdp.exe\u{202c}\u{2066}\x07Title {}", "A".repeat(400));
        let clean = sanitize_pdf_label(&evil, MAX_TITLE_CHARS);
        assert!(!clean.chars().any(|c| c.is_control()));
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains('\u{202c}'));
        assert!(!clean.contains('\u{2066}'));
        assert_eq!(clean.chars().count(), MAX_TITLE_CHARS);

        let dump = format!(
            "Title:          \u{202e}evil.exe\u{202c} {}\nPages:          2\nPage size:      612 x 792 pts\n",
            "B".repeat(300)
        );
        let info = parse_pdfinfo(&dump).unwrap();
        assert_eq!(info.title.chars().count(), MAX_TITLE_CHARS);
        assert!(!info.title.contains('\u{202e}'));
    }

    #[test]
    fn test_search_words_caps_matches_uses_partition_point_and_cancels() {
        let mut pw = PageWords::default();
        for n in 0..10_200 {
            pw.push("hit", [n as f32, 0.0, n as f32 + 1.0, 10.0]);
        }
        let pages = [pw];
        let hits = search_words(&pages, "hit");
        assert_eq!(hits.len(), MAX_MATCHES);
        assert_eq!(hits[0].rects, vec![[0.0, 0.0, 1.0, 10.0]]);
        assert_eq!(hits[99].rects, vec![[99.0, 0.0, 100.0, 10.0]]);

        let mut checks = 0usize;
        let aborted = search_words_cancellable(&pages, "hit", || {
            checks += 1;
            checks > 2
        });
        assert!(aborted.is_none());
    }

    #[test]
    fn test_doc_layout_vertical_stack_mixed_sizes_and_centering() {
        let layout = DocLayout::build([(800, 1000), (1200, 700), (600, 900)], 16, 12);
        assert_eq!(layout.pages.len(), 3);
        assert_eq!(layout.pages[0], PageGeom { page: 1, y: 16, w: 800, h: 1000 });
        assert_eq!(layout.pages[1], PageGeom { page: 2, y: 1028, w: 1200, h: 700 });
        assert_eq!(layout.pages[2], PageGeom { page: 3, y: 1740, w: 600, h: 900 });
        assert_eq!(layout.total_h, 1740 + 900 + 16);
        assert_eq!(layout.max_page_w, 1200);

        // Viewport wider than widest page: no horizontal scroll, each page centred.
        assert_eq!(layout.max_scroll(1400, 800), (0, layout.total_h - 800));
        assert_eq!(layout.page_x(800, 0, 1400, 0), 300);
        assert_eq!(layout.page_x(1200, 0, 1400, 0), 100);

        // Viewport narrower than widest page: horizontal scroll spans widest page, narrower pages centred in canvas.
        assert_eq!(layout.max_scroll(1000, 800), (1200 + 32 - 1000, layout.total_h - 800));
        assert_eq!(layout.page_x(1200, 0, 1000, 0), 16);
        assert_eq!(layout.page_x(800, 0, 1000, 0), 16 + 200);
        assert_eq!(layout.page_x(1200, 0, 1000, 100), 16 - 100);
    }

    #[test]
    fn test_doc_layout_visible_range_current_page_and_anchor_on_500_pages() {
        let dims = std::iter::repeat_n((800, 1000), 500);
        let layout = DocLayout::build(dims, 32, 24);
        let vp_h = 900;
        let expected_h = 32 + 500 * 1000 + 499 * 24 + 32;
        assert_eq!(layout.total_h, expected_h);
        let (_, max_y) = layout.max_scroll(1000, vp_h);
        assert_eq!(max_y, expected_h - i64::from(vp_h));

        // Top and bottom edges map to page 1 and page 500.
        assert_eq!(layout.current_page(0, vp_h), 1);
        assert_eq!(layout.current_page(max_y, vp_h), 500);

        // Jump to page 250 lands right at page 250 with no previous page sliver.
        let y250 = layout.page_scroll_y(250, vp_h);
        let g250 = layout.page(250).unwrap();
        assert_eq!(y250, g250.y - 24);
        assert_eq!(layout.current_page(y250, vp_h), 250);
        assert_eq!(layout.visible_range(y250, vp_h, 0), Some((250, 250)));

        // Crossing boundary from page 250 into page 251: visible range includes both, current_page flips at midpoint.
        let boundary = g250.y + 1000 - i64::from(vp_h) / 2;
        assert_eq!(layout.visible_range(boundary, vp_h, 0), Some((250, 251)));
        assert_eq!(layout.current_page(boundary - 20, vp_h), 250);
        assert_eq!(layout.current_page(boundary + 40, vp_h), 251);

        // Anchor math preserves exact page & fractional offset.
        let (ap, rel) = layout.anchor_at(g250.y + 250).unwrap();
        assert_eq!(ap, 250);
        assert!((rel - 0.25).abs() < 1e-6);

        // Empty layout never panics.
        let empty = DocLayout::default();
        assert_eq!(empty.max_scroll(800, 600), (0, 0));
        assert_eq!(empty.visible_range(0, 600, 0), None);
        assert_eq!(empty.current_page(0, 600), 1);
        assert_eq!(empty.anchor_at(100), None);
    }
}
