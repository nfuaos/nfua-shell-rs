//! Pure PDF logic without X11 or I/O: tool output parsing, pixel transforms, zoom arithmetic,
//! text search and the rendered-page cache.

/// 100 % zoom means 96 DPI at desktop scale 1.0.
pub const BASE_DPI: f32 = 96.0;
/// Smallest zoom reachable with the zoom buttons and keys.
pub const MIN_ZOOM: f32 = 0.25;
/// Smallest zoom of Fit Width / Fit Page, so a page still fits a small window.
pub const MIN_FIT_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 4.0;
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
                let clean: String = v.trim().chars().filter(|c| !c.is_control()).collect();
                title = Some(clean);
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
    for (d, s) in bgra.chunks_exact_mut(4).zip(rgb.chunks_exact(3)) {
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
    for p in buf.chunks_exact_mut(4) {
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
    for (i, dst) in out.chunks_exact_mut(4).enumerate() {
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

/// Every occurrence of `query` (case-insensitive, any whitespace matches any whitespace).
pub fn search_words(pages: &[PageWords], query: &str) -> Vec<Match> {
    let needle = fold_text(query);
    if needle.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        for (start, _) in page.text.match_indices(&needle) {
            let end = start + needle.len();
            let rects = page
                .words
                .iter()
                .filter(|(s, e, _)| *s < end && *e > start)
                .map(|(_, _, r)| *r)
                .collect();
            hits.push(Match {
                page: i as u32 + 1,
                rects,
            });
        }
    }
    hits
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
    pix: Pixmap,
}

/// LRU cache holding one raster per page, bounded by page count and bytes.
///
/// A zoom, rotation or document change starts a new generation. Rasters of older generations
/// are refused on insert. Those already cached only serve as a stretched preview.
pub struct PageCache {
    max_pages: usize,
    max_bytes: usize,
    generation: u64,
    /// Least recently used first.
    entries: Vec<CachedPage>,
}

impl PageCache {
    pub fn new(max_pages: usize, max_bytes: usize) -> Self {
        Self {
            max_pages: max_pages.max(1),
            max_bytes,
            generation: 1,
            entries: Vec::new(),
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

    /// Store a raster. Returns `false` when it belongs to an older generation. `viewed` is the
    /// page on screen: it and its direct neighbours are never evicted.
    pub fn insert(&mut self, generation: u64, rotation: u8, page: u32, pix: Pixmap, viewed: u32) -> bool {
        if generation != self.generation {
            return false;
        }
        self.entries.retain(|e| e.page != page);
        self.entries.push(CachedPage {
            page,
            generation,
            rotation,
            pix,
        });
        while self.entries.len() > self.max_pages || self.bytes() > self.max_bytes {
            let evictable = |e: &CachedPage| e.page.abs_diff(viewed) > 1;
            let current = self.generation;
            let victim = self
                .entries
                .iter()
                .position(|e| evictable(e) && e.generation != current)
                .or_else(|| self.entries.iter().position(evictable));
            match victim {
                Some(i) => {
                    self.entries.remove(i);
                }
                None => break,
            }
        }
        true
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
