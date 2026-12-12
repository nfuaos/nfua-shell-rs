//! NFUA OS boot logo: the 3×3 emblem with strict 90° corners, drawn the same way at every stage
//! of the boot (UKI `.splash` BMP for the EFI stub, raw framebuffer pixels for `nfua-splash`, the
//! GRUB background PNG), so the picture never moves or changes between stages.
//!
//! Geometry rules:
//! - The emblem is designed at 100 % on a 1920×1080 screen: 96 px square, gap `96 / 14 = 6`,
//!   cell `(96 - 2·6) / 3 = 28` (the same integer formula as the desktop's
//!   `ShmSurface::draw_nfua_logo_3x3`).
//! - Larger screens use an **integer** zoom `s = max(1, min(W / 1920, H / 1080))`, so every
//!   cell edge stays on a whole pixel (pixel-art grid, no seams, no anti-aliasing).
//! - The emblem is centred with floor division, `x = (W - size) / 2`, which is exactly where
//!   the EFI stub puts a `size × size` splash bitmap, so stub pixels and painter pixels match.
//! - Only three colours ever appear: background, blue `#38bdf8`, yellow `#ffd700` (center).

#![forbid(unsafe_code)]

/// 8-bit sRGB colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// Outer eight cells.
pub const BLUE: Rgb = Rgb(0x38, 0xbd, 0xf8);
/// Center cell.
pub const YELLOW: Rgb = Rgb(0xff, 0xd7, 0x00);
/// Screen background (the firmware and the EFI stub clear to black).
pub const BACKGROUND: Rgb = Rgb(0, 0, 0);

/// Emblem edge at 100 % (logical pixels).
pub const BASE_SIZE: u32 = 96;
/// Reference screen for 100 %.
pub const BASE_SCREEN: (u32, u32) = (1920, 1080);
/// Largest integer zoom accepted.
pub const MAX_SCALE: u32 = 8;

/// Integer zoom for a screen: `max(1, min(W / 1920, H / 1080))`, capped at [`MAX_SCALE`].
pub fn auto_scale(width: u32, height: u32) -> u32 {
    (width / BASE_SCREEN.0).min(height / BASE_SCREEN.1).clamp(1, MAX_SCALE)
}

/// Placed emblem in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Logo {
    /// Integer zoom (1 = 100 %, 2 = 200 %, ...).
    pub scale: u32,
    /// Cell edge.
    pub cell: u32,
    /// Gap between cells.
    pub gap: u32,
    /// Whole emblem edge (`3·cell + 2·gap`).
    pub size: u32,
    /// Left edge on the screen (may be negative when the screen is smaller than the emblem).
    pub x: i64,
    /// Top edge on the screen.
    pub y: i64,
}

impl Logo {
    /// Emblem for a `width × height` screen at the automatic integer zoom.
    pub fn for_screen(width: u32, height: u32) -> Logo {
        Logo::with_scale(width, height, auto_scale(width, height))
    }

    /// Emblem for a `width × height` screen at an explicit integer zoom (clamped to 1..=8).
    pub fn with_scale(width: u32, height: u32, scale: u32) -> Logo {
        let s = scale.clamp(1, MAX_SCALE);
        let gap1 = (BASE_SIZE / 14).max(1);
        let cell1 = ((BASE_SIZE - 2 * gap1) / 3).max(1);
        let (cell, gap) = (cell1 * s, gap1 * s);
        let size = 3 * cell + 2 * gap;
        Logo {
            scale: s,
            cell,
            gap,
            size,
            x: (i64::from(width) - i64::from(size)).div_euclid(2),
            y: (i64::from(height) - i64::from(size)).div_euclid(2),
        }
    }

    /// The same emblem moved to the top-left corner (for a `size × size` bitmap).
    pub fn at_origin(self) -> Logo {
        Logo { x: 0, y: 0, ..self }
    }

    /// The nine cells as `(x, y, edge, colour)`, row by row.
    pub fn cells(&self) -> [(i64, i64, u32, Rgb); 9] {
        let mut out = [(0, 0, 0, BLUE); 9];
        for r in 0..3u32 {
            for c in 0..3u32 {
                let col = if r == 1 && c == 1 { YELLOW } else { BLUE };
                out[(r * 3 + c) as usize] = (
                    self.x + i64::from(c * (self.cell + self.gap)),
                    self.y + i64::from(r * (self.cell + self.gap)),
                    self.cell,
                    col,
                );
            }
        }
        out
    }

    /// Which cell column/row (0..3) an emblem-relative coordinate falls in, if any.
    fn axis_cell(&self, rel: i64) -> Option<u32> {
        if rel < 0 || rel >= i64::from(self.size) {
            return None;
        }
        let pitch = i64::from(self.cell + self.gap);
        let idx = rel / pitch;
        (rel % pitch < i64::from(self.cell)).then_some(idx as u32)
    }

    /// Colour of screen pixel `(px, py)`: a cell colour or `bg`.
    pub fn color_at(&self, px: i64, py: i64, bg: Rgb) -> Rgb {
        match (self.axis_cell(px - self.x), self.axis_cell(py - self.y)) {
            (Some(1), Some(1)) => YELLOW,
            (Some(_), Some(_)) => BLUE,
            _ => bg,
        }
    }
}

/// One colour channel of a packed pixel (`fb_bitfield` in fbdev terms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    pub offset: u8,
    pub length: u8,
}

/// Packed little-endian truecolor pixel layout (8 to 32 bits per pixel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub red: Channel,
    pub green: Channel,
    pub blue: Channel,
    /// Alpha / padding channel; when present it is written fully opaque.
    pub transp: Channel,
}

const fn ch(offset: u8, length: u8) -> Channel {
    Channel { offset, length }
}

impl PixelFormat {
    /// DRM `XRGB8888`: 32-bit word `x:R:G:B`, memory order B, G, R, x (EFI GOP BGRReserved).
    pub const XRGB8888: PixelFormat =
        PixelFormat { bits_per_pixel: 32, red: ch(16, 8), green: ch(8, 8), blue: ch(0, 8), transp: ch(24, 0) };
    /// DRM `BGRX8888`: 32-bit word `B:G:R:x`, memory order x, R, G, B.
    pub const BGRX8888: PixelFormat =
        PixelFormat { bits_per_pixel: 32, red: ch(8, 8), green: ch(16, 8), blue: ch(24, 8), transp: ch(0, 0) };
    /// DRM `RGBX8888`: 32-bit word `R:G:B:x`, memory order x, B, G, R.
    pub const RGBX8888: PixelFormat =
        PixelFormat { bits_per_pixel: 32, red: ch(24, 8), green: ch(16, 8), blue: ch(8, 8), transp: ch(0, 0) };
    /// DRM `XBGR8888`: 32-bit word `x:B:G:R`, memory order R, G, B, x (EFI GOP RGBReserved).
    pub const XBGR8888: PixelFormat =
        PixelFormat { bits_per_pixel: 32, red: ch(0, 8), green: ch(8, 8), blue: ch(16, 8), transp: ch(24, 0) };
    /// DRM `RGB888`: 24-bit, memory order B, G, R.
    pub const RGB888: PixelFormat =
        PixelFormat { bits_per_pixel: 24, red: ch(16, 8), green: ch(8, 8), blue: ch(0, 8), transp: ch(0, 0) };
    /// DRM `RGB565`: 16-bit.
    pub const RGB565: PixelFormat =
        PixelFormat { bits_per_pixel: 16, red: ch(11, 5), green: ch(5, 6), blue: ch(0, 5), transp: ch(0, 0) };

    /// Bytes per pixel, or `None` for layouts this crate does not pack (palette, < 8 bpp, > 32).
    pub fn bytes_per_pixel(&self) -> Option<usize> {
        match self.bits_per_pixel {
            8 | 16 | 24 | 32 => Some(usize::from(self.bits_per_pixel / 8)),
            _ => None,
        }
    }

    /// True when every channel fits inside the pixel word.
    pub fn is_valid(&self) -> bool {
        let Some(_) = self.bytes_per_pixel() else { return false };
        let bits = u32::from(self.bits_per_pixel);
        [self.red, self.green, self.blue, self.transp]
            .iter()
            .all(|c| c.length <= 8 && u32::from(c.offset) + u32::from(c.length) <= bits)
            && self.red.length > 0
            && self.green.length > 0
            && self.blue.length > 0
    }

    fn put(c: Channel, v: u8) -> u32 {
        if c.length == 0 {
            return 0;
        }
        (u32::from(v) >> (8 - c.length)) << c.offset
    }

    /// The pixel word for a colour (padding/alpha bits all ones).
    pub fn pack(&self, col: Rgb) -> u32 {
        let alpha = if self.transp.length > 0 { Self::put(self.transp, 0xff) } else { 0 };
        Self::put(self.red, col.0) | Self::put(self.green, col.1) | Self::put(self.blue, col.2) | alpha
    }

    /// The pixel bytes in memory order (little-endian word, `bytes_per_pixel` long).
    pub fn pixel_bytes(&self, col: Rgb) -> ([u8; 4], usize) {
        (self.pack(col).to_le_bytes(), self.bytes_per_pixel().unwrap_or(4))
    }
}

/// Error from a canvas paint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaintError {
    /// The pixel format cannot be packed.
    UnsupportedFormat(u8),
    /// `stride` is smaller than one row of pixels, or the buffer is too short.
    BufferTooSmall { needed: usize, have: usize },
    /// The sizes overflow this computer's address space.
    TooLarge,
}

impl std::fmt::Display for PaintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PaintError::UnsupportedFormat(b) => write!(f, "unsupported pixel format ({b} bits per pixel)"),
            PaintError::BufferTooSmall { needed, have } => {
                write!(f, "framebuffer too small: {needed} bytes needed, {have} mapped")
            }
            PaintError::TooLarge => f.write_str("framebuffer size overflows"),
        }
    }
}

impl std::error::Error for PaintError {}

/// The emblem as rows of packed pixels for a `width`-pixel-wide screen: every row is one of
/// three precomputed patterns (background, or an emblem row with cells), plus the byte ranges of
/// a row that must be written. Lets a painter write row by row into memory it does not own as a
/// Rust slice (a shared framebuffer mapping), with all sizes checked once here.
#[derive(Debug, Clone)]
pub struct Rows {
    row_bytes: usize,
    height: u32,
    bg: Vec<u8>,
    cells: [Vec<u8>; 3],
    /// Byte ranges of the three cells in a cell row (clipped to the screen).
    cell_spans: Vec<(usize, usize)>,
    logo: Logo,
    clear: bool,
}

impl Rows {
    /// Rows for a `width × height` screen. With `clear` every row is written in full; without it
    /// only the emblem cells are.
    pub fn new(width: u32, height: u32, fmt: &PixelFormat, logo: &Logo, clear: bool) -> Result<Rows, PaintError> {
        if !fmt.is_valid() {
            return Err(PaintError::UnsupportedFormat(fmt.bits_per_pixel));
        }
        let bpp = fmt.bytes_per_pixel().ok_or(PaintError::UnsupportedFormat(fmt.bits_per_pixel))?;
        let row_bytes = (width as usize).checked_mul(bpp).ok_or(PaintError::TooLarge)?;
        let fill = |row: &mut [u8], col: Rgb| {
            let (px, n) = fmt.pixel_bytes(col);
            for d in row.chunks_exact_mut(n) {
                d.copy_from_slice(&px[..n]);
            }
        };
        let mut bg = vec![0u8; row_bytes];
        fill(&mut bg, BACKGROUND);
        let mut cells: [Vec<u8>; 3] = [bg.clone(), bg.clone(), bg.clone()];
        let mut cell_spans = Vec::with_capacity(3);
        for c in 0..3u32 {
            let x0 = logo.x + i64::from(c * (logo.cell + logo.gap));
            let x1 = x0 + i64::from(logo.cell);
            // clipped to the screen; the multiplication cannot overflow (<= row_bytes)
            let (a, b) = (x0.clamp(0, i64::from(width)) as usize * bpp, x1.clamp(0, i64::from(width)) as usize * bpp);
            if a < b {
                for (r, row) in cells.iter_mut().enumerate() {
                    fill(&mut row[a..b], if r == 1 && c == 1 { YELLOW } else { BLUE });
                }
                cell_spans.push((a, b));
            }
        }
        Ok(Rows { row_bytes, height, bg, cells, cell_spans, logo: *logo, clear })
    }

    /// Bytes of one visible row (`width · bytes per pixel`).
    pub fn row_bytes(&self) -> usize {
        self.row_bytes
    }

    /// Row `y`: its pixel bytes and the byte ranges of it to write (none: leave the row as is).
    pub fn row(&self, y: u32) -> (&[u8], Vec<(usize, usize)>) {
        if y >= self.height {
            return (&self.bg, Vec::new());
        }
        let rel = i64::from(y) - self.logo.y;
        let pitch = i64::from(self.logo.cell + self.logo.gap);
        let in_cell_row = rel >= 0 && rel < i64::from(self.logo.size) && rel % pitch < i64::from(self.logo.cell);
        match (in_cell_row, self.clear) {
            (true, true) => (&self.cells[(rel / pitch) as usize], vec![(0, self.row_bytes)]),
            (true, false) => (&self.cells[(rel / pitch) as usize], self.cell_spans.clone()),
            (false, true) => (&self.bg, vec![(0, self.row_bytes)]),
            (false, false) => (&self.bg, Vec::new()),
        }
    }
}

/// Bytes a `height`-row area with rows `stride` apart spans: `stride · (height − 1) + row_bytes`,
/// checked (`None` on overflow or when `stride < row_bytes`).
pub fn span_bytes(stride: usize, height: u32, row_bytes: usize) -> Option<usize> {
    if stride < row_bytes {
        return None;
    }
    match height {
        0 => Some(0),
        h => stride.checked_mul(h as usize - 1)?.checked_add(row_bytes),
    }
}

/// Paint the emblem into a packed framebuffer.
///
/// `buf` starts at the visible pixel `(0, 0)`; rows are `stride` bytes apart. With `clear` the
/// whole visible area becomes [`BACKGROUND`]; without it only the emblem cells are written.
/// Bytes past `width · bpp` in each row (pitch padding) are never touched.
pub fn paint(
    buf: &mut [u8],
    width: u32,
    height: u32,
    stride: usize,
    fmt: &PixelFormat,
    logo: &Logo,
    clear: bool,
) -> Result<(), PaintError> {
    let rows = Rows::new(width, height, fmt, logo, clear)?;
    if height == 0 || width == 0 {
        return Ok(());
    }
    let row_bytes = rows.row_bytes();
    let needed = span_bytes(stride, height, row_bytes).ok_or(PaintError::BufferTooSmall { needed: row_bytes, have: buf.len() })?;
    if buf.len() < needed {
        return Err(PaintError::BufferTooSmall { needed, have: buf.len() });
    }
    for y in 0..height {
        // y < height, so y · stride + row_bytes <= needed <= buf.len()
        let off = y as usize * stride;
        let (src, spans) = rows.row(y);
        for (a, b) in spans {
            buf[off + a..off + b].copy_from_slice(&src[a..b]);
        }
    }
    Ok(())
}

/// A whole `width × height` frame (no pitch padding) in `fmt`.
pub fn render_raw(width: u32, height: u32, fmt: &PixelFormat, logo: &Logo) -> Result<Vec<u8>, PaintError> {
    let bpp = fmt.bytes_per_pixel().ok_or(PaintError::UnsupportedFormat(fmt.bits_per_pixel))?;
    let stride = (width as usize).checked_mul(bpp).ok_or(PaintError::TooLarge)?;
    let mut buf = vec![0u8; stride.checked_mul(height as usize).ok_or(PaintError::TooLarge)?];
    paint(&mut buf, width, height, stride, fmt, logo, true)?;
    Ok(buf)
}

/// Uncompressed Windows BMP (`BITMAPINFOHEADER`, 24-bit `BI_RGB`, bottom-up) of exactly the
/// emblem square (`logo.size × logo.size`), for the UKI `.splash` section. The EFI stub clears the
/// screen to black and centres the bitmap at `((W - size) / 2, (H - size) / 2)`, which is
/// [`Logo::for_screen`]'s placement.
pub fn render_bmp(logo: &Logo) -> Vec<u8> {
    let l = logo.at_origin();
    let n = l.size;
    let row = (n as usize * 3).div_ceil(4) * 4;
    let image = row * n as usize;
    let off = 14 + 40;
    let total = off + image;
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(b"BM");
    v.extend_from_slice(&(total as u32).to_le_bytes());
    v.extend_from_slice(&[0; 4]);
    v.extend_from_slice(&(off as u32).to_le_bytes());
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&(n as i32).to_le_bytes());
    v.extend_from_slice(&(n as i32).to_le_bytes()); // positive = bottom-up
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&24u16.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    v.extend_from_slice(&(image as u32).to_le_bytes());
    v.extend_from_slice(&2835i32.to_le_bytes()); // 72 dpi
    v.extend_from_slice(&2835i32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..n).rev() {
        let start = v.len();
        for x in 0..n {
            let c = l.color_at(i64::from(x), i64::from(y), BACKGROUND);
            v.extend_from_slice(&[c.2, c.1, c.0]);
        }
        v.resize(start + row, 0);
    }
    v
}

/// Lossless RGB PNG of the whole `width × height` screen (GRUB `background_image`).
#[cfg(feature = "png")]
pub fn render_png(width: u32, height: u32, logo: &Logo) -> Result<Vec<u8>, String> {
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height {
        for x in 0..width {
            let c = logo.color_at(i64::from(x), i64::from(y), BACKGROUND);
            rgb.extend_from_slice(&[c.0, c.1, c.2]);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Best);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(&rgb).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Parse a `WIDTHxHEIGHT` mode string (`1920x1080`, also `1920,1080` as in fbdev `virtual_size`).
pub fn parse_mode(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once(['x', 'X', ','])?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0 && h > 0 && w <= 16384 && h <= 16384).then_some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const SCREENS: [(u32, u32); 6] = [(1366, 768), (1920, 1080), (2560, 1440), (3840, 2160), (800, 600), (5120, 2880)];

    #[test]
    fn scale_is_integer_100_and_200_percent() {
        assert_eq!(auto_scale(1366, 768), 1);
        assert_eq!(auto_scale(1920, 1080), 1);
        assert_eq!(auto_scale(2560, 1440), 1);
        assert_eq!(auto_scale(3840, 2160), 2);
        assert_eq!(auto_scale(7680, 4320), 4);
        assert_eq!(auto_scale(640, 480), 1);
        assert_eq!(auto_scale(100_000, 100_000), MAX_SCALE);
    }

    #[test]
    fn geometry_matches_the_desktop_formula_and_zooms_exactly() {
        let l1 = Logo::for_screen(1920, 1080);
        assert_eq!((l1.cell, l1.gap, l1.size), (28, 6, 96));
        assert_eq!((l1.x, l1.y), (912, 492));
        let l2 = Logo::for_screen(3840, 2160);
        assert_eq!((l2.cell, l2.gap, l2.size), (56, 12, 192));
        assert_eq!((l2.x, l2.y), (1824, 984));
        // the 200 % emblem is the 100 % one zoomed 2x, pixel for pixel
        for y in 0..192i64 {
            for x in 0..192i64 {
                assert_eq!(
                    l2.at_origin().color_at(x, y, BACKGROUND),
                    l1.at_origin().color_at(x / 2, y / 2, BACKGROUND)
                );
            }
        }
        // desktop: gap = size / 14, cell = (size - 2 gap) / 3
        assert_eq!(l1.gap, BASE_SIZE / 14);
        assert_eq!(l1.cell, (BASE_SIZE - 2 * l1.gap) / 3);
    }

    #[test]
    fn placement_is_the_efi_stub_centring() {
        for (w, h) in SCREENS {
            let l = Logo::for_screen(w, h);
            assert_eq!(l.x, (i64::from(w) - i64::from(l.size)) / 2, "{w}x{h}");
            assert_eq!(l.y, (i64::from(h) - i64::from(l.size)) / 2, "{w}x{h}");
        }
    }

    fn frame(w: u32, h: u32) -> (Logo, Vec<Rgb>) {
        let l = Logo::for_screen(w, h);
        let raw = render_raw(w, h, &PixelFormat::XRGB8888, &l).unwrap();
        let px = raw.as_chunks::<4>().0.iter().map(|p| Rgb(p[2], p[1], p[0])).collect();
        (l, px)
    }

    #[test]
    fn only_three_colours_no_antialiasing() {
        for (w, h) in SCREENS {
            let (_, px) = frame(w, h);
            let set: HashSet<Rgb> = px.iter().copied().collect();
            assert_eq!(set, HashSet::from([BACKGROUND, BLUE, YELLOW]), "{w}x{h}");
        }
    }

    #[test]
    fn cells_are_exact_squares_with_90_degree_corners_on_a_3x3_grid() {
        for (w, h) in SCREENS {
            let (l, px) = frame(w, h);
            let at = |x: i64, y: i64| px[(y * i64::from(w) + x) as usize];
            let blue = px.iter().filter(|&&c| c == BLUE).count() as u64;
            let yellow = px.iter().filter(|&&c| c == YELLOW).count() as u64;
            let cell2 = u64::from(l.cell) * u64::from(l.cell);
            assert_eq!(blue, 8 * cell2, "{w}x{h}");
            assert_eq!(yellow, cell2, "{w}x{h}");
            for (i, (cx, cy, e, col)) in l.cells().into_iter().enumerate() {
                let e = i64::from(e);
                // grid pitch
                assert_eq!(cx - l.x, (i as i64 % 3) * i64::from(l.cell + l.gap));
                assert_eq!(cy - l.y, (i as i64 / 3) * i64::from(l.cell + l.gap));
                // the four corner pixels are the cell colour, their outward diagonal neighbours
                // are background: a sharp 90-degree corner, no rounding
                for (x, y, dx, dy) in [(cx, cy, -1, -1), (cx + e - 1, cy, 1, -1), (cx, cy + e - 1, -1, 1), (cx + e - 1, cy + e - 1, 1, 1)] {
                    assert_eq!(at(x, y), col);
                    assert_eq!(at(x + dx, y + dy), BACKGROUND);
                    assert_eq!(at(x + dx, y), BACKGROUND);
                    assert_eq!(at(x, y + dy), BACKGROUND);
                }
                // fully filled
                for y in cy..cy + e {
                    for x in cx..cx + e {
                        assert_eq!(at(x, y), col);
                    }
                }
            }
        }
    }

    #[test]
    fn pixel_formats_pack_correctly() {
        let c = Rgb(0x12, 0x34, 0x56);
        assert_eq!(PixelFormat::XRGB8888.pixel_bytes(c).0, [0x56, 0x34, 0x12, 0x00]);
        assert_eq!(PixelFormat::BGRX8888.pixel_bytes(c).0, [0x00, 0x12, 0x34, 0x56]);
        assert_eq!(PixelFormat::RGBX8888.pixel_bytes(c).0, [0x00, 0x56, 0x34, 0x12]);
        assert_eq!(PixelFormat::XBGR8888.pixel_bytes(c).0, [0x12, 0x34, 0x56, 0x00]);
        let (b, n) = PixelFormat::RGB888.pixel_bytes(c);
        assert_eq!((&b[..n], n), (&[0x56, 0x34, 0x12][..], 3));
        // RGB565 of #38bdf8: r=7, g=47, b=31
        assert_eq!(PixelFormat::RGB565.pack(BLUE), (7 << 11) | (47 << 5) | 31);
        assert_eq!(PixelFormat::RGB565.pixel_bytes(BLUE).1, 2);
        for f in [PixelFormat::XRGB8888, PixelFormat::BGRX8888, PixelFormat::RGBX8888, PixelFormat::RGB888, PixelFormat::RGB565] {
            assert!(f.is_valid());
        }
        let pal = PixelFormat { bits_per_pixel: 4, ..PixelFormat::RGB565 };
        assert!(!pal.is_valid());
    }

    #[test]
    fn paint_respects_pitch_padding_and_no_clear_mode() {
        let (w, h) = (300u32, 200u32);
        let stride = w as usize * 3 + 7;
        let mut buf = vec![0xAAu8; stride * h as usize];
        let l = Logo::for_screen(w, h);
        paint(&mut buf, w, h, stride, &PixelFormat::RGB888, &l, true).unwrap();
        for y in 0..h as usize {
            assert!(buf[y * stride + w as usize * 3..(y + 1) * stride].iter().all(|&b| b == 0xAA), "row {y} padding");
            for x in 0..w as usize {
                let p = &buf[y * stride + x * 3..y * stride + x * 3 + 3];
                let c = l.color_at(x as i64, y as i64, BACKGROUND);
                assert_eq!(p, [c.2, c.1, c.0]);
            }
        }
        // no-clear: only cell pixels change, background and gaps stay untouched
        let mut buf = vec![0x11u8; stride * h as usize];
        paint(&mut buf, w, h, stride, &PixelFormat::RGB888, &l, false).unwrap();
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = &buf[y * stride + x * 3..y * stride + x * 3 + 3];
                match l.color_at(x as i64, y as i64, BACKGROUND) {
                    BACKGROUND => assert_eq!(p, [0x11, 0x11, 0x11]),
                    c => assert_eq!(p, [c.2, c.1, c.0]),
                }
            }
        }
    }

    #[test]
    fn paint_rejects_short_buffers_and_bad_formats() {
        let l = Logo::for_screen(64, 64);
        let mut small = vec![0u8; 10];
        assert!(matches!(
            paint(&mut small, 64, 64, 256, &PixelFormat::XRGB8888, &l, true),
            Err(PaintError::BufferTooSmall { .. })
        ));
        let mut buf = vec![0u8; 64 * 64 * 4];
        assert!(paint(&mut buf, 64, 64, 100, &PixelFormat::XRGB8888, &l, true).is_err(), "stride < row");
        let bad = PixelFormat { bits_per_pixel: 1, ..PixelFormat::XRGB8888 };
        assert_eq!(paint(&mut buf, 64, 64, 256, &bad, &l, true), Err(PaintError::UnsupportedFormat(1)));
    }

    #[test]
    fn checked_sizes_never_wrap() {
        let fmt = PixelFormat::XRGB8888;
        let logo = Logo::for_screen(64, 64);
        // a stride * height that wraps (or a row wider than the address space) is refused
        assert_eq!(span_bytes(usize::MAX / 2, 3, 16), None);
        assert_eq!(span_bytes(8, 2, 16), None, "stride shorter than a row");
        assert_eq!(span_bytes(256, 1, 256), Some(256));
        assert_eq!(span_bytes(256, 0, 256), Some(0));
        let mut buf = vec![0u8; 64];
        assert!(paint(&mut buf, 16, 4, usize::MAX / 2, &fmt, &logo, true).is_err());
        assert_eq!(render_raw(u32::MAX, u32::MAX, &fmt, &logo), Err(PaintError::TooLarge), "refused before allocating");
        // rows: full rows when clearing, only the cells otherwise, nothing outside the emblem
        let l = Logo::with_scale(200, 100, 1);
        let rows = Rows::new(200, 100, &fmt, &l, false).unwrap();
        assert_eq!(rows.row_bytes(), 800);
        assert!(rows.row(0).1.is_empty());
        let (_, spans) = rows.row(l.y as u32);
        assert_eq!(spans.len(), 3);
        assert!(spans.iter().all(|&(a, b)| a < b && b <= 800 && a % 4 == 0 && b % 4 == 0));
        let full = Rows::new(200, 100, &fmt, &l, true).unwrap();
        assert_eq!(full.row(0).1, [(0, 800)]);
        assert!(full.row(100).1.is_empty(), "past the last row");
    }

    #[test]
    fn tiny_screen_clips_instead_of_failing() {
        let l = Logo::for_screen(50, 40);
        assert!(l.x < 0 && l.y < 0);
        let raw = render_raw(50, 40, &PixelFormat::XRGB8888, &l).unwrap();
        assert_eq!(raw.len(), 50 * 40 * 4);
    }

    #[test]
    fn bmp_header_and_pixels_are_valid() {
        for (w, h) in SCREENS {
            let l = Logo::for_screen(w, h);
            let b = render_bmp(&l);
            let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
            let u16_at = |o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap());
            assert_eq!(&b[..2], b"BM");
            assert_eq!(u32_at(2) as usize, b.len());
            assert_eq!(u32_at(10), 54);
            assert_eq!(u32_at(14), 40);
            assert_eq!(u32_at(18), l.size);
            assert_eq!(u32_at(22) as i32, l.size as i32);
            assert_eq!(u16_at(26), 1);
            assert_eq!(u16_at(28), 24);
            assert_eq!(u32_at(30), 0);
            let row = (l.size as usize * 3).div_ceil(4) * 4;
            assert_eq!(u32_at(34) as usize, row * l.size as usize);
            // decode (bottom-up) and compare with the geometry
            for y in 0..l.size as usize {
                let src = 54 + (l.size as usize - 1 - y) * row;
                for x in 0..l.size as usize {
                    let p = &b[src + x * 3..src + x * 3 + 3];
                    let c = l.at_origin().color_at(x as i64, y as i64, BACKGROUND);
                    assert_eq!(p, [c.2, c.1, c.0]);
                }
            }
            // stub-centred bitmap pixels == painter pixels
            let (_, px) = frame(w, h);
            let ox = (i64::from(w) - i64::from(l.size)) / 2;
            let oy = (i64::from(h) - i64::from(l.size)) / 2;
            for y in 0..l.size as i64 {
                for x in 0..l.size as i64 {
                    let (sx, sy) = (ox + x, oy + y);
                    if sx >= 0 && sy >= 0 && sx < i64::from(w) && sy < i64::from(h) {
                        let src = 54 + (l.size as usize - 1 - y as usize) * row + x as usize * 3;
                        let c = px[(sy * i64::from(w) + sx) as usize];
                        assert_eq!(&b[src..src + 3], [c.2, c.1, c.0]);
                    }
                }
            }
        }
    }

    #[test]
    fn modes_parse() {
        assert_eq!(parse_mode("3840x2160"), Some((3840, 2160)));
        assert_eq!(parse_mode("1920,1080\n"), Some((1920, 1080)));
        assert_eq!(parse_mode("0x10"), None);
        assert_eq!(parse_mode("abc"), None);
    }

    #[cfg(feature = "png")]
    #[test]
    fn png_round_trips() {
        let (w, h) = (640u32, 360u32);
        let l = Logo::for_screen(w, h);
        let data = render_png(w, h, &l).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(data));
        let mut r = dec.read_info().unwrap();
        let mut out = vec![0; r.output_buffer_size()];
        let info = r.next_frame(&mut out).unwrap();
        assert_eq!((info.width, info.height), (w, h));
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                let c = l.color_at(i64::from(x), i64::from(y), BACKGROUND);
                assert_eq!(&out[i..i + 3], [c.0, c.1, c.2]);
            }
        }
    }
}
