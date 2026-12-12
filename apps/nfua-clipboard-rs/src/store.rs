//! Persistent clipboard history store 100% disk-format compatible with
//! `nfua-clipboard/store.py` (`~/.local/share/nfua/clipboard/`).
//!
//! Layout:
//! - `index.json` (+ atomic `index.json.bak` backup, version 1)
//! - `data/<id>/f<n>` (raw MIME bytes per format)
//! - `data/<id>/thumb.png` (scaled thumbnail PNG for image items, max 640x240 px)
//! - `cleared/<timestamp>-<hex>/items.json` + moved item dirs for 1-hour Restore

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Cursor, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths;
use serde_json::{json, Value};

pub const INDEX_VERSION: i64 = 1;
pub const TEXT_CAP: usize = 16 << 20;
/// All picture formats of one item together (a lossless 4K screenshot fits easily).
pub const IMAGE_CAP: usize = 64 << 20;
pub const ITEM_CAP: usize = 96 << 20;
pub const PREVIEW_CHARS: usize = 4000;
pub const THUMB_MAX_W: u32 = 640;
pub const THUMB_MAX_H: u32 = 240;
pub const CLEARED_KEEP: usize = 5;
pub const RESTORE_WINDOW_SECS: f64 = 3600.0;
#[allow(dead_code)]
pub const CLEARED_DAYS: f64 = RESTORE_WINDOW_SECS / 86400.0;

fn create_private_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)
}

/// Write a private (`0600`) file and flush it to the disk before returning.
pub fn write_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = create_private_file(path)?;
    f.write_all(bytes)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    f.sync_all()
}

/// Flush a directory's entries (new, renamed and removed names) to the disk.
pub fn sync_dir(path: &Path) -> std::io::Result<()> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?
        .sync_all()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    Text,
    Image,
    Files,
}

impl ItemKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Files => "files",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "image" => Some(Self::Image),
            "files" => Some(Self::Files),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClipItem {
    pub id: String,
    pub time: f64,
    pub pinned: bool,
    pub kind: ItemKind,
    pub preview: String,
    /// `(mime, filename, size)`
    pub formats: Vec<(String, String, usize)>,
    pub files: Vec<String>,
    pub cut: bool,
    pub w: u32,
    pub h: u32,
    pub key: String,
    pub size: usize,
    pub thumb: String,
    pub file: String,
}

impl ClipItem {
    pub fn to_json(&self) -> Value {
        let fmts: Vec<Value> = self
            .formats
            .iter()
            .map(|(m, n, sz)| json!([m, n, sz]))
            .collect();
        json!({
            "id": self.id,
            "time": self.time,
            "pinned": self.pinned,
            "kind": self.kind.as_str(),
            "preview": self.preview,
            "formats": fmts,
            "files": self.files,
            "cut": self.cut,
            "w": self.w,
            "h": self.h,
            "key": self.key,
            "size": self.size,
            "thumb": self.thumb,
            "file": self.file,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ClearedBatch {
    pub path: PathBuf,
    pub count: usize,
    pub cleared_at: f64,
}

#[derive(Debug, Clone)]
pub struct DecodedThumb {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
    pub has_alpha: bool,
}

pub struct ClipStore {
    pub root: PathBuf,
    pub items: Vec<ClipItem>,
    pub max_recent: usize,
    pub max_pinned: usize,
    pub budget_bytes: usize,
    pub dirty: bool,
    pub recovered: String,
    pub persist_unpinned: bool,
    ram_payloads: HashMap<String, Vec<(String, Vec<u8>)>>,
    ram_thumbs: HashMap<String, Vec<u8>>,
    /// Item folders and files to remove once an index without them is on disk.
    after_publish: Vec<PathBuf>,
    index_sink: Option<IndexSink>,
}

pub fn now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Deterministic 128-bit FNV-1a hex digest for content deduplication.
pub fn content_hash(prefix: &[u8], data: &[u8]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in prefix.iter().chain(data.iter()) {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add(0x9e);
    }
    format!("{h1:016x}{h2:016x}")
}

fn valid_id(id: &str) -> bool {
    (16..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_data_name(name: &str) -> bool {
    if name == "thumb.png" {
        return true;
    }
    if let Some(rest) = name.strip_prefix('f') {
        return (1..=4).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Percent-decode a `file://` URI path into a local filesystem path.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a `text/uri-list` buffer into local file paths if EVERY non-comment line is a `file://` URI.
pub fn parse_file_urls(uri_list: &[u8]) -> Option<Vec<String>> {
    let text = String::from_utf8_lossy(uri_list);
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let rest = line.strip_prefix("file://")?;
        // Strip optional host part (`file://localhost/path` or `file:///path`)
        let path_part = if rest.starts_with('/') {
            rest
        } else {
            let idx = rest.find('/')?;
            &rest[idx..]
        };
        out.push(percent_decode(path_part));
    }
    (!out.is_empty()).then_some(out)
}

/// Read `(width, height)` from a PNG header without full decode.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 {
        return None;
    }
    if &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

/// Picture size from the header of a PNG, BMP, JPEG or WebP file. `None` = not such a picture.
pub fn image_dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let le16 = |o: usize| Some(u32::from(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?)));
    let be16 = |o: usize| Some(u32::from(u16::from_be_bytes(b.get(o..o + 2)?.try_into().ok()?)));
    let le32 = |o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
    let dims = if b.starts_with(b"\x89PNG") {
        png_dimensions(b)?
    } else if b.starts_with(b"BM") {
        if le32(14)? == 12 {
            (le16(18)?, le16(20)?)
        } else {
            // A negative height means top-down rows.
            (le32(18)?, (le32(22)? as i32).unsigned_abs())
        }
    } else if b.starts_with(b"\xff\xd8") {
        let mut o = 2usize;
        loop {
            if *b.get(o)? != 0xff {
                return None;
            }
            let marker = *b.get(o + 1)?;
            match marker {
                0xff => o += 1,
                0x01 | 0xd0..=0xd8 => o += 2,
                0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                    break (be16(o + 7)?, be16(o + 5)?);
                }
                _ => o += 2 + be16(o + 2)?.max(2) as usize,
            }
        }
    } else if b.starts_with(b"RIFF") && b.get(8..12)? == b"WEBP" {
        match b.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let v = le32(21)?;
                ((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => ((le32(24)? & 0xff_ffff) + 1, (le32(26)? >> 8) + 1),
            _ => return None,
        }
    } else {
        return None;
    };
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

/// Scratch memory one picture preview may take at once: the copied bytes, the decoder's rows,
/// the RGBA pixels and the small re-encoded thumbnail together. A 4K screenshot needs about
/// 75 MiB, a lossless 8K one about 270 MiB and goes without a preview.
pub const DECODE_BUDGET: usize = 160 << 20;
/// Scaled pixels plus the re-encoded thumbnail PNG (with room for PNG overhead).
const THUMB_SCRATCH: usize = 2 * (THUMB_MAX_W as usize * THUMB_MAX_H as usize * 4) + (64 << 10);

/// What the `IHDR` chunk of a PNG declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngHeader {
    pub w: u32,
    pub h: u32,
    pub bit_depth: u8,
    pub color_type: u8,
}

/// Parse the `IHDR` chunk without touching the image data. `None` = not a well-formed PNG
/// header (wrong signature, wrong chunk, zero size or an impossible depth/colour pair).
pub fn png_header(b: &[u8]) -> Option<PngHeader> {
    if b.len() < 33 || &b[0..8] != b"\x89PNG\r\n\x1a\n" || b[8..12] != [0, 0, 0, 13] || &b[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
    let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
    let (bit_depth, color_type) = (b[24], b[25]);
    let valid = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        _ => false,
    };
    // The PNG specification caps both sides at 2^31 - 1.
    (valid && w > 0 && h > 0 && w <= i32::MAX as u32 && h <= i32::MAX as u32)
        .then_some(PngHeader { w, h, bit_depth, color_type })
}

/// Bytes per pixel the decoder hands out with `EXPAND | STRIP_16`.
fn expanded_channels(color_type: u8) -> usize {
    match color_type {
        0 => 1,
        4 => 2,
        2 => 3,
        // Palette pictures turn into RGB, or RGBA when they carry transparency.
        3 | 6 => 4,
        _ => 4,
    }
}

/// Every byte a decode of `encoded_len` bytes with this header holds at its peak, `extra` on
/// top. `None` = the sum does not even fit the address space.
pub fn png_decode_cost(hdr: &PngHeader, encoded_len: usize, extra: usize) -> Option<usize> {
    let px = (hdr.w as usize).checked_mul(hdr.h as usize)?;
    let rgba = px.checked_mul(4)?;
    // The decoder keeps two raw lines (unfiltering) plus its own bookkeeping.
    let line = png_line_bytes(hdr)?;
    let decoder = line.checked_mul(2)?.checked_add(DECODER_OVERHEAD)?;
    // RGBA pictures are decoded straight into the output; the others need their own rows.
    let rows = if hdr.color_type == 6 {
        0
    } else {
        (hdr.w as usize).checked_mul(expanded_channels(hdr.color_type))?.checked_mul(hdr.h as usize)?
    };
    encoded_len.checked_add(decoder)?.checked_add(rows)?.checked_add(rgba)?.checked_add(extra)
}

/// Metadata chunks (ICC profile, text) and inflate state the decoder may hold.
const DECODER_OVERHEAD: usize = 8 << 20;

/// One raw (still filtered) line as the file stores it, filter byte included.
fn png_line_bytes(hdr: &PngHeader) -> Option<usize> {
    let samples = match hdr.color_type {
        0 | 3 => 1usize,
        4 => 2,
        2 => 3,
        _ => 4,
    };
    let bits = (hdr.w as usize).checked_mul(samples)?.checked_mul(usize::from(hdr.bit_depth))?;
    bits.div_ceil(8).checked_add(1)
}

/// True when a preview of this PNG fits [`DECODE_BUDGET`]; decided from the header alone.
pub fn png_preview_fits(bytes: &[u8], extra: usize) -> bool {
    png_header(bytes)
        .and_then(|h| png_decode_cost(&h, bytes.len(), extra))
        .is_some_and(|c| c <= DECODE_BUDGET)
}

/// Decode a PNG buffer into `(width, height, rgba8_bytes)`. The dimensions are checked against
/// [`DECODE_BUDGET`] (with `extra` bytes the caller still needs) before anything is allocated,
/// and the decoder itself is held to what is left.
pub fn decode_png_rgba(bytes: &[u8], extra: usize) -> Option<(u32, u32, Vec<u8>)> {
    let hdr = png_header(bytes)?;
    let cost = png_decode_cost(&hdr, bytes.len(), extra)?;
    if cost > DECODE_BUDGET {
        return None;
    }
    let rgba_len = (hdr.w as usize) * (hdr.h as usize) * 4;
    let limits = png::Limits {
        bytes: png_line_bytes(&hdr)? * 2 + DECODER_OVERHEAD,
    };
    let mut dec = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let (out_color, out_depth) = reader.output_color_type();
    if out_depth != png::BitDepth::Eight {
        return None;
    }
    let info = reader.info();
    if (info.width, info.height) != (hdr.w, hdr.h) {
        return None;
    }
    let buf_size = reader.output_buffer_size();
    if out_color == png::ColorType::Rgba {
        if buf_size != rgba_len {
            return None;
        }
        let mut rgba = vec![0u8; rgba_len];
        reader.next_frame(&mut rgba).ok()?;
        return Some((hdr.w, hdr.h, rgba));
    }
    // Never more than the header promised: the cost above was computed from it.
    let rows_cap = hdr.w as usize * expanded_channels(hdr.color_type) * hdr.h as usize;
    if buf_size > rows_cap {
        return None;
    }
    let mut raw = vec![0u8; buf_size];
    let info = reader.next_frame(&mut raw).ok()?;
    let src = &raw[..info.buffer_size()];
    let mut rgba = vec![0u8; rgba_len];
    match info.color_type {
        png::ColorType::Rgb => {
            for (d, s) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<3>().0.iter()) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for (d, s) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<2>().0.iter()) {
                d[0] = s[0];
                d[1] = s[0];
                d[2] = s[0];
                d[3] = s[1];
            }
        }
        png::ColorType::Grayscale => {
            for (d, &g) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(src.iter()) {
                d[0] = g;
                d[1] = g;
                d[2] = g;
                d[3] = 255;
            }
        }
        png::ColorType::Rgba | png::ColorType::Indexed => return None,
    }
    Some((hdr.w, hdr.h, rgba))
}

/// Decode a PNG file into a BGRA `DecodedThumb` ready for `ShmSurface::blit_bgra_scaled`
/// (swapped in place: no second pixel buffer).
pub fn decode_png_thumb(bytes: &[u8]) -> Option<DecodedThumb> {
    let (w, h, mut bgra) = decode_png_rgba(bytes, 0)?;
    let mut has_alpha = false;
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        if px[3] < 255 {
            has_alpha = true;
        }
    }
    Some(DecodedThumb {
        w,
        h,
        bgra,
        has_alpha,
    })
}

/// Scale RGBA pixels with a crisp premultiplied box filter and encode a PNG thumbnail
/// bounded to `THUMB_MAX_W x THUMB_MAX_H` device pixels (matching `capture.py::_thumb`).
/// `None` when the picture is broken or its decode would not fit [`DECODE_BUDGET`].
fn build_thumbnail_png(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>, String)> {
    let (sw, sh, rgba) = decode_png_rgba(png_bytes, THUMB_SCRATCH)?;
    // The identity is every pixel: two large screenshots can shrink to the same thumbnail.
    let pix_hash = content_hash(format!("image{sw}x{sh}").as_bytes(), &rgba);
    let (tw, th, scaled) = if sw > THUMB_MAX_W || sh > THUMB_MAX_H {
        let sx = THUMB_MAX_W as f64 / sw as f64;
        let sy = THUMB_MAX_H as f64 / sh as f64;
        let k = sx.min(sy);
        let dw = ((sw as f64 * k).round() as u32).max(1);
        let dh = ((sh as f64 * k).round() as u32).max(1);
        let out = box_downscale_rgba(&rgba, sw, sh, dw, dh);
        drop(rgba);
        (dw, dh, out)
    } else {
        (sw, sh, rgba)
    };
    let mut out_png = Vec::new();
    {
        let mut enc = png::Encoder::new(BufWriter::new(&mut out_png), tw, th);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&scaled).ok()?;
    }
    Some((sw, sh, out_png, pix_hash))
}
fn box_downscale_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dw as usize) * (dh as usize) * 4];
    let sx_scale = sw as f32 / dw as f32;
    let sy_scale = sh as f32 / dh as f32;
    for dy in 0..dh {
        let sy0 = ((dy as f32) * sy_scale).floor() as u32;
        let sy1 = (((dy + 1) as f32) * sy_scale)
            .ceil()
            .max(sy0 as f32 + 1.0)
            .min(sh as f32) as u32;
        for dx in 0..dw {
            let sx0 = ((dx as f32) * sx_scale).floor() as u32;
            let sx1 = (((dx + 1) as f32) * sx_scale)
                .ceil()
                .max(sx0 as f32 + 1.0)
                .min(sw as f32) as u32;
            let mut ar = 0u64;
            let mut ag = 0u64;
            let mut ab = 0u64;
            let mut aa = 0u64;
            let mut cnt = 0u64;
            for sy in sy0..sy1 {
                let row = (sy as usize) * (sw as usize);
                for sx in sx0..sx1 {
                    let off = (row + sx as usize) * 4;
                    if off + 3 < src.len() {
                        let a = u64::from(src[off + 3]);
                        ar += u64::from(src[off]) * a;
                        ag += u64::from(src[off + 1]) * a;
                        ab += u64::from(src[off + 2]) * a;
                        aa += a;
                        cnt += 1;
                    }
                }
            }
            let doff = ((dy as usize) * (dw as usize) + dx as usize) * 4;
            if cnt > 0 && aa > 0 {
                dst[doff] = (ar / aa).min(255) as u8;
                dst[doff + 1] = (ag / aa).min(255) as u8;
                dst[doff + 2] = (ab / aa).min(255) as u8;
                dst[doff + 3] = (aa / cnt).min(255) as u8;
            }
        }
    }
    dst
}

/// Strip HTML tags and basic entities for `Paste as plain text` fallback.
pub fn strip_html_plain(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

/// Append secondary formats within the per-format and per-item limits.
fn push_extras(payload: &mut Vec<(String, Vec<u8>)>, extras: Vec<(String, Vec<u8>)>) {
    let mut total: usize = payload.iter().map(|(_, d)| d.len()).sum();
    for (mime, data) in extras {
        if !data.is_empty() && data.len() <= TEXT_CAP && total + data.len() <= ITEM_CAP {
            total += data.len();
            payload.push((mime, data));
        }
    }
}

/// One `index.json` to publish, and what may be removed once it is out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexWrite {
    pub root: PathBuf,
    pub bytes: Vec<u8>,
    pub then_remove: Vec<PathBuf>,
}

/// Where [`ClipStore::save`] hands index writes when they run on another thread.
pub type IndexSink = Box<dyn Fn(IndexWrite)>;

/// Write `index.json` durably: a private temp file flushed to disk, renamed over the index, the
/// folder flushed, then the backup refreshed. The retired paths go afterwards in any case: an
/// index that still names them only loses those items at the next start.
pub fn publish_index(w: IndexWrite) -> bool {
    let idx = w.root.join("index.json");
    let tmp = w.root.join(format!("index.json.tmp.{}", std::process::id()));
    let mut ok = false;
    if let Ok(mut f) = create_private_file(&tmp) {
        ok = f.write_all(&w.bytes).is_ok()
            && f.sync_all().is_ok()
            && fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).is_ok()
            && fs::rename(&tmp, &idx).is_ok();
    }
    if ok {
        let _ = sync_dir(&w.root);
        backup_valid_index(&w.root);
    } else {
        let _ = fs::remove_file(&tmp);
    }
    for p in w.then_remove {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {
                let _ = fs::remove_dir_all(&p);
            }
            Ok(_) => {
                let _ = fs::remove_file(&p);
            }
            Err(_) => {}
        }
    }
    ok
}

fn backup_valid_index(root: &Path) {
    let idx = root.join("index.json");
    let Ok(raw) = fs::read(&idx) else {
        return;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
        return;
    };
    if !val.get("items").is_some_and(Value::is_array) {
        return;
    }
    let bak = root.join("index.json.bak");
    let bak_tmp = root.join(format!("index.json.bak.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&bak_tmp);
    // Write to a fresh private inode (never hard-link `idx`), so in-place
    // truncation or corruption of `index.json` never corrupts `index.json.bak`.
    if let Ok(mut f) = create_private_file(&bak_tmp) {
        if f.write_all(&raw).is_ok() && f.sync_all().is_ok() {
            let _ = fs::set_permissions(&bak_tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&bak_tmp, &bak);
        } else {
            let _ = fs::remove_file(&bak_tmp);
        }
    }
}

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// A fresh item id: milliseconds plus a per-process counter (any thread may ask).
pub fn new_item_id() -> String {
    let seq = ID_SEQ.fetch_add(1, AtomicOrdering::Relaxed).wrapping_add(1);
    let ms = (now_secs_f64() * 1000.0) as u64;
    let mix = (seq ^ (u64::from(std::process::id()) << 8)) & 0xffff;
    format!("{:012x}{:04x}", ms & 0xffff_ffff_ffff, mix)
}

/// What one copy brought, before it becomes a history item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Captured {
    Text {
        text: String,
        extras: Vec<(String, Vec<u8>)>,
    },
    Image {
        images: Vec<(String, Vec<u8>)>,
        extras: Vec<(String, Vec<u8>)>,
    },
    Files {
        uri_list: Vec<u8>,
        cut: bool,
        extras: Vec<(String, Vec<u8>)>,
    },
}

/// Payload and thumbnail PNG of an item kept in memory only.
type RamPayload = (Vec<(String, Vec<u8>)>, Option<Vec<u8>>);

/// A new item ready to join the history: hashed, its preview built, and its payload either
/// flushed to `data/<id>` or kept in memory (history without persistence).
#[derive(Debug)]
pub struct PreparedItem {
    pub item: ClipItem,
    ram: Option<RamPayload>,
    staged: bool,
}

fn blank_item(kind: ItemKind, preview: String, key: String) -> ClipItem {
    ClipItem {
        id: new_item_id(),
        time: now_secs_f64(),
        pinned: false,
        kind,
        preview,
        formats: Vec::new(),
        files: Vec::new(),
        cut: false,
        w: 0,
        h: 0,
        key,
        size: 0,
        thumb: String::new(),
        file: String::new(),
    }
}

/// Turn a copy into an item with its payload and thumbnail: the slow part (hashing, decoding,
/// thumbnail encoding), meant for a worker thread. `None` = nothing worth keeping.
#[allow(clippy::type_complexity)]
pub fn build_item(
    captured: Captured,
) -> Option<(ClipItem, Vec<(String, Vec<u8>)>, Option<Vec<u8>>)> {
    match captured {
        Captured::Text { text, extras } => {
            if text.trim().is_empty() || text.len() > TEXT_CAP {
                return None;
            }
            let preview: String = text.chars().take(PREVIEW_CHARS).collect();
            let raw = text.into_bytes();
            let key = content_hash(b"text", &raw);
            let mut payload = vec![("text/plain".to_string(), raw)];
            push_extras(&mut payload, extras);
            Some((blank_item(ItemKind::Text, preview, key), payload, None))
        }
        Captured::Image { mut images, extras } => {
            images.retain(|(_, d)| image_dimensions(d).is_some());
            if images.iter().map(|(_, d)| d.len()).sum::<usize>() > IMAGE_CAP {
                images.truncate(1);
            }
            let (mime, first) = images.first().filter(|(_, d)| d.len() <= IMAGE_CAP)?;
            // Formats without a decoder here, and pictures too big to decode within the
            // budget, go without a preview (decided from the header, before any allocation).
            let decoded = if mime == "image/png" {
                build_thumbnail_png(first)
            } else {
                None
            };
            let (w, h, thumb_png, key) = match decoded {
                Some((w, h, thumb, key)) => (w, h, Some(thumb), key),
                None => {
                    let (w, h) = image_dimensions(first)?;
                    (w, h, None, content_hash(mime.as_bytes(), first))
                }
            };
            let mut payload = images;
            push_extras(&mut payload, extras);
            let mut item = blank_item(ItemKind::Image, format!("{w} x {h}"), key);
            item.w = w;
            item.h = h;
            Some((item, payload, thumb_png))
        }
        Captured::Files {
            uri_list,
            cut,
            extras,
        } => {
            let files = parse_file_urls(&uri_list)?;
            if uri_list.len() > TEXT_CAP {
                return None;
            }
            let mut key_src = Vec::with_capacity(uri_list.len() + 3);
            key_src.extend_from_slice(&uri_list);
            if cut {
                key_src.extend_from_slice(b"cut");
            }
            let key = content_hash(b"files", &key_src);
            let preview = files
                .iter()
                .take(200)
                .map(|p| {
                    p.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(p.as_str())
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut payload = vec![("text/uri-list".to_string(), uri_list)];
            push_extras(&mut payload, extras);
            let mut item = blank_item(ItemKind::Files, preview, key);
            item.files = files.into_iter().take(500).collect();
            item.cut = cut;
            Some((item, payload, None))
        }
    }
}

/// [`build_item`], then the payload goes to `data/<id>` (flushed, see [`stage_on_disk`]) when
/// the history is persisted, or stays in memory when it is not.
pub fn prepare_item(captured: Captured, data_path: &Path, persist: bool) -> Option<PreparedItem> {
    let (mut item, payload, thumb) = build_item(captured)?;
    if !persist {
        let mut total = 0usize;
        for (n, (mime, data)) in payload.iter().enumerate() {
            total = total.saturating_add(data.len());
            item.formats.push((mime.clone(), format!("f{n}"), data.len()));
        }
        item.size = total;
        return Some(PreparedItem {
            item,
            ram: Some((payload, thumb)),
            staged: false,
        });
    }
    if !stage_on_disk(data_path, &mut item, payload, thumb.as_deref()) {
        return None;
    }
    Some(PreparedItem {
        item,
        ram: None,
        staged: true,
    })
}

/// Write an item's payload to `data/<id>.part`, flush every file and the folder, move it to
/// `data/<id>` and flush `data`: once this returns `true`, an index naming the item is safe.
pub fn stage_on_disk(
    data_path: &Path,
    item: &mut ClipItem,
    payload: Vec<(String, Vec<u8>)>,
    thumb_png: Option<&[u8]>,
) -> bool {
    if !valid_id(&item.id) {
        return false;
    }
    let final_dir = data_path.join(&item.id);
    let tmp_dir = data_path.join(format!("{}.part", item.id));
    let _ = fs::remove_dir_all(&tmp_dir);
    if fs::create_dir_all(&tmp_dir).is_err() {
        return false;
    }
    let _ = fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o700));
    let mut total = 0usize;
    item.formats.clear();
    for (n, (mime, data)) in payload.into_iter().enumerate() {
        let fname = format!("f{n}");
        if write_private_bytes(&tmp_dir.join(&fname), &data).is_err() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return false;
        }
        total = total.saturating_add(data.len());
        item.formats.push((mime, fname, data.len()));
    }
    if let Some(tpng) = thumb_png {
        if write_private_bytes(&tmp_dir.join("thumb.png"), tpng).is_ok() {
            item.thumb = "thumb.png".into();
        }
    }
    item.size = total;
    if sync_dir(&tmp_dir).is_err() || fs::rename(&tmp_dir, &final_dir).is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return false;
    }
    let _ = sync_dir(data_path);
    true
}

impl ClipStore {
    pub fn open(root: PathBuf, max_recent: usize, max_pinned: usize, budget_mb: usize) -> Self {
        let mut st = Self {
            root,
            items: Vec::new(),
            max_recent: max_recent.max(1),
            max_pinned: max_pinned.max(1),
            budget_bytes: budget_mb.max(1).saturating_mul(1024 * 1024),
            dirty: false,
            recovered: String::new(),
            persist_unpinned: true,
            ram_payloads: HashMap::new(),
            ram_thumbs: HashMap::new(),
            after_publish: Vec::new(),
            index_sink: None,
        };
        st.load();
        st
    }

    /// Enable or disable persisting unpinned items to disk. When `false`, unpinned items stay
    /// strictly in RAM (never written to `data/<id>`, `index.json`, or `cleared/`).
    pub fn set_persist_unpinned(&mut self, persist: bool) {
        self.persist_unpinned = persist;
        if !persist {
            let cleared_root = self.root.join("cleared");
            if cleared_root.exists() {
                let _ = fs::remove_dir_all(&cleared_root);
            }
        }
    }

    pub fn data_path(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn index_path(&self) -> PathBuf {
        self.root.join("index.json")
    }

    pub fn item_dir(&self, id: &str) -> Option<PathBuf> {
        if !valid_id(id) {
            return None;
        }
        Some(self.data_path().join(id))
    }

    pub fn thumb_path(&self, item: &ClipItem) -> Option<PathBuf> {
        if self.ram_payloads.contains_key(&item.id) || self.ram_thumbs.contains_key(&item.id) {
            return None;
        }
        if item.thumb.is_empty() || !valid_data_name(&item.thumb) {
            return None;
        }
        Some(self.item_dir(&item.id)?.join(&item.thumb))
    }

    /// Bytes of the item's thumbnail PNG, from memory or from `data/<id>/thumb.png`.
    pub fn thumb_bytes(&self, item: &ClipItem) -> Option<Vec<u8>> {
        if let Some(t) = self.ram_thumbs.get(&item.id) {
            return Some(t.clone());
        }
        fs::read(self.thumb_path(item)?).ok()
    }

    /// The first stored picture of an item that has no thumbnail, read only when its preview
    /// fits [`DECODE_BUDGET`] (the PNG header is looked at first).
    pub fn preview_source(&self, item: &ClipItem) -> Option<Vec<u8>> {
        let (mime, name, _) = item.formats.iter().find(|(m, _, _)| m == "image/png")?;
        if let Some(mem) = self.ram_payloads.get(&item.id) {
            return mem
                .iter()
                .find(|(m, _)| m == mime)
                .filter(|(_, b)| png_preview_fits(b, 0))
                .map(|(_, b)| b.clone());
        }
        if !valid_data_name(name) {
            return None;
        }
        let path = self.item_dir(&item.id)?.join(name);
        let mut head = [0u8; 33];
        let mut f = File::open(&path).ok()?;
        std::io::Read::read_exact(&mut f, &mut head).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        let hdr = png_header(&head)?;
        if png_decode_cost(&hdr, len, 0)? > DECODE_BUDGET {
            return None;
        }
        fs::read(path).ok()
    }

    pub fn load(&mut self) {
        let dp = self.data_path();
        let _ = fs::create_dir_all(&dp);
        let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&dp, fs::Permissions::from_mode(0o700));
        self.recovered.clear();
        self.dirty = false;

        let idx = self.index_path();
        let bak = self.root.join("index.json.bak");
        let has_data = fs::read_dir(&dp)
            .ok()
            .and_then(|mut it| it.next())
            .is_some();
        let has_bak = bak.exists();

        let mut orphan_cleanup = true;
        let (mut items, ok, missing) = self.read_index_checked(&idx);
        if missing {
            if has_bak || has_data {
                let (bak_items, ok_bak, _) = self.read_index_checked(&bak);
                items = bak_items;
                self.recovered = if ok_bak {
                    "backup".into()
                } else {
                    "none".into()
                };
                self.dirty = true;
                orphan_cleanup = false;
            }
        } else if !ok {
            let bad = self.root.join("index.json.corrupt");
            if idx.exists() && !bad.exists() {
                let _ = fs::rename(&idx, &bad);
            }
            let (bak_items, ok_bak, _) = self.read_index_checked(&bak);
            items = bak_items;
            self.recovered = if ok_bak {
                "backup".into()
            } else {
                "none".into()
            };
            self.dirty = true;
            orphan_cleanup = false;
        }

        items.sort_by(|a, b| {
            b.time
                .partial_cmp(&a.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.items = items;
        if orphan_cleanup {
            self.drop_orphans();
        }
        self.prune_cleared();
    }

    fn read_index_checked(&self, path: &Path) -> (Vec<ClipItem>, bool, bool) {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), false, true),
            Err(_) => return (Vec::new(), false, false),
        };
        let val: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return (Vec::new(), false, false),
        };
        let Some(arr) = val.get("items").and_then(Value::as_array) else {
            return (Vec::new(), false, false);
        };
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for d in arr {
            let Some(obj) = d.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !valid_id(id) || !seen.insert(id.to_string()) {
                continue;
            }
            let Some(kind) = obj
                .get("kind")
                .and_then(Value::as_str)
                .and_then(ItemKind::parse)
            else {
                continue;
            };
            let Some(dir) = self.item_dir(id) else {
                continue;
            };
            let mut formats = Vec::new();
            if let Some(fa) = obj.get("formats").and_then(Value::as_array) {
                for f in fa {
                    if let Some(a) = f.as_array() {
                        if a.len() >= 3 {
                            if let (Some(m), Some(n), Some(sz)) =
                                (a[0].as_str(), a[1].as_str(), a[2].as_u64())
                            {
                                if valid_data_name(n) {
                                    formats.push((m.to_string(), n.to_string(), sz as usize));
                                }
                            }
                        }
                    }
                }
            }
            if formats.is_empty() || !formats.iter().all(|(_, n, _)| dir.join(n).is_file()) {
                continue;
            }
            let mut thumb = obj
                .get("thumb")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !thumb.is_empty() && (!valid_data_name(&thumb) || !dir.join(&thumb).is_file()) {
                thumb.clear();
            }
            let files: Vec<String> = obj
                .get("files")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            items.push(ClipItem {
                id: id.to_string(),
                time: obj.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                pinned: obj.get("pinned").and_then(Value::as_bool).unwrap_or(false),
                kind,
                preview: obj
                    .get("preview")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                formats,
                files,
                cut: obj.get("cut").and_then(Value::as_bool).unwrap_or(false),
                w: obj.get("w").and_then(Value::as_u64).unwrap_or(0) as u32,
                h: obj.get("h").and_then(Value::as_u64).unwrap_or(0) as u32,
                key: obj
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                size: obj.get("size").and_then(Value::as_u64).unwrap_or(0) as usize,
                thumb,
                file: obj
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        (items, true, false)
    }

    fn drop_orphans(&self) {
        let known: HashSet<&str> = self.items.iter().map(|i| i.id.as_str()).collect();
        let Ok(entries) = fs::read_dir(self.data_path()) else {
            return;
        };
        for ent in entries.flatten() {
            let name = ent.file_name();
            if let Some(s) = name.to_str() {
                if !known.contains(s) {
                    let _ = fs::remove_dir_all(ent.path());
                }
            }
        }
    }

    pub fn save(&mut self) {
        let _ = fs::create_dir_all(self.data_path());
        let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(self.data_path(), fs::Permissions::from_mode(0o700));
        let persisted_items: Vec<Value> = self
            .items
            .iter()
            .filter(|it| self.persist_unpinned || it.pinned)
            .map(ClipItem::to_json)
            .collect();
        let doc = json!({
            "version": INDEX_VERSION,
            "items": persisted_items,
        });
        let Ok(bytes) = serde_json::to_vec(&doc) else {
            return;
        };
        let write = IndexWrite {
            root: self.root.clone(),
            bytes,
            then_remove: std::mem::take(&mut self.after_publish),
        };
        match self.index_sink.as_ref() {
            Some(sink) => {
                sink(write);
                self.dirty = false;
            }
            None => {
                if publish_index(write) {
                    self.dirty = false;
                }
            }
        }
    }

    /// Hand every index write to `sink` (a writer thread) instead of writing in place. `None`
    /// writes in place again; the caller must have finished the sink's queue by then.
    pub fn set_index_sink(&mut self, sink: Option<IndexSink>) {
        self.index_sink = sink;
    }

    /// Remove `path` once the next index no longer names it.
    fn retire(&mut self, path: PathBuf) {
        if !self.after_publish.contains(&path) {
            self.after_publish.push(path);
        }
    }

    fn newest_time(&self) -> f64 {
        self.items
            .iter()
            .map(|i| i.time)
            .fold(0.0f64, f64::max)
    }

    fn sort_items(&mut self) {
        self.items.sort_by(|a, b| {
            b.time
                .partial_cmp(&a.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    /// Display order: pinned first, then unpinned; newest first within each group.
    pub fn ordered_indices(&self, filter: &str) -> Vec<usize> {
        let needle = filter.to_lowercase();
        let mut pinned = Vec::new();
        let mut unpinned = Vec::new();
        for (i, it) in self.items.iter().enumerate() {
            if !needle.is_empty() && !it.preview.to_lowercase().contains(&needle) {
                continue;
            }
            if it.pinned {
                pinned.push(i);
            } else {
                unpinned.push(i);
            }
        }
        pinned.extend(unpinned);
        pinned
    }

    pub fn read_formats(&self, item: &ClipItem) -> Vec<(String, Vec<u8>)> {
        if let Some(mem) = self.ram_payloads.get(&item.id) {
            return mem.clone();
        }
        let Some(dir) = self.item_dir(&item.id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (mime, name, _) in &item.formats {
            if valid_data_name(name) {
                if let Ok(bytes) = fs::read(dir.join(name)) {
                    out.push((mime.clone(), bytes));
                }
            }
        }
        out
    }

    /// One stored format, without reading the others (pictures are large).
    fn read_format(&self, item: &ClipItem, mime: &str) -> Option<Vec<u8>> {
        if let Some(mem) = self.ram_payloads.get(&item.id) {
            return mem.iter().find(|(m, _)| m == mime).map(|(_, b)| b.clone());
        }
        let (_, name, _) = item.formats.iter().find(|(m, _, _)| m == mime)?;
        if !valid_data_name(name) {
            return None;
        }
        fs::read(self.item_dir(&item.id)?.join(name)).ok()
    }

    pub fn read_plain_text(&self, item: &ClipItem) -> Option<String> {
        if let Some(bytes) = self.read_format(item, "text/plain") {
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
        if item.kind == ItemKind::Files && !item.files.is_empty() {
            return Some(item.files.join("\n"));
        }
        if item.kind == ItemKind::Image {
            return None;
        }
        if let Some(bytes) = self.read_format(item, "text/html") {
            let txt = strip_html_plain(&String::from_utf8_lossy(&bytes));
            if !txt.is_empty() {
                return Some(txt);
            }
        }
        None
    }

    /// Only the newest item keeps a picture in several formats; older ones keep the first, so an
    /// uncompressed twin does not eat the history's disk budget.
    fn drop_spare_pictures(&mut self) {
        let data = self.data_path();
        let mut gone = Vec::new();
        for it in self.items.iter_mut().skip(1) {
            let mut seen = false;
            let mut freed = 0;
            it.formats.retain(|(m, n, sz)| {
                if !m.starts_with("image/") {
                    return true;
                }
                if !seen {
                    seen = true;
                    return true;
                }
                if !self.ram_payloads.contains_key(&it.id) && valid_data_name(n) {
                    gone.push(data.join(&it.id).join(n));
                }
                freed += sz;
                false
            });
            if let Some(mem) = self.ram_payloads.get_mut(&it.id) {
                let mut seen_m = false;
                mem.retain(|(m, _)| {
                    if !m.starts_with("image/") {
                        return true;
                    }
                    if !seen_m {
                        seen_m = true;
                        return true;
                    }
                    false
                });
            }
            it.size = it.size.saturating_sub(freed);
        }
        for p in gone {
            self.retire(p);
        }
    }

    fn write_item_to_disk(
        &self,
        item: &mut ClipItem,
        payload: Vec<(String, Vec<u8>)>,
        thumb_png: Option<&[u8]>,
    ) -> bool {
        stage_on_disk(&self.data_path(), item, payload, thumb_png)
    }

    /// Add a prepared item (see [`prepare_item`]) to the history. The same content copied again
    /// replaces the older item, which keeps its pin; its files go once the new index is out.
    pub fn commit(&mut self, prepared: PreparedItem) -> bool {
        let PreparedItem {
            mut item,
            mut ram,
            mut staged,
        } = prepared;
        let old = if item.key.is_empty() {
            None
        } else {
            self.items.iter().position(|e| e.key == item.key)
        };
        let pinned = old.is_some_and(|i| self.items[i].pinned);
        let want_disk = self.persist_unpinned || pinned;
        if want_disk && !staged {
            let (payload, thumb) = ram.take().unwrap_or_default();
            if !self.write_item_to_disk(&mut item, payload, thumb.as_deref()) {
                return false;
            }
            staged = true;
        } else if !want_disk && staged {
            // Persistence was turned off while the copy was read: keep it in memory only.
            let payload = self.read_formats(&item);
            let thumb = self
                .thumb_path(&item)
                .and_then(|p| fs::read(p).ok());
            if let Some(dir) = self.item_dir(&item.id) {
                let _ = fs::remove_dir_all(dir);
            }
            item.thumb.clear();
            ram = Some((payload, thumb));
            staged = false;
        }
        debug_assert!(staged || ram.is_some());
        if let Some(pos) = old {
            let prev = self.items.remove(pos);
            self.ram_payloads.remove(&prev.id);
            self.ram_thumbs.remove(&prev.id);
            item.pinned = prev.pinned;
            if item.file.is_empty() {
                item.file = prev.file.clone();
            }
            if let Some(dir) = self.item_dir(&prev.id) {
                if dir.exists() {
                    self.retire(dir);
                }
            }
        }
        if let Some((payload, thumb)) = ram {
            self.ram_payloads.insert(item.id.clone(), payload);
            if let Some(t) = thumb {
                self.ram_thumbs.insert(item.id.clone(), t);
            }
        }
        item.time = now_secs_f64().max(self.newest_time() + 1e-6);
        self.items.insert(0, item);
        self.sort_items();
        self.drop_spare_pictures();
        self.trim();
        self.dirty = true;
        self.save();
        true
    }

    fn add_captured(&mut self, captured: Captured) -> bool {
        match prepare_item(captured, &self.data_path(), self.persist_unpinned) {
            Some(p) => self.commit(p),
            None => false,
        }
    }

    pub fn add_text(&mut self, text: &str) -> bool {
        self.add_text_with(text, Vec::new())
    }

    /// Text plus whatever else the source offered for it (`text/html`, a small picture …).
    pub fn add_text_with(&mut self, text: &str, extras: Vec<(String, Vec<u8>)>) -> bool {
        self.add_captured(Captured::Text {
            text: text.to_string(),
            extras,
        })
    }

    pub fn add_image_png(&mut self, png_bytes: &[u8]) -> bool {
        self.add_image(
            vec![("image/png".to_string(), png_bytes.to_vec())],
            Vec::new(),
        )
    }

    /// A picture in one or more formats, best first, plus other data of the same copy.
    pub fn add_image(
        &mut self,
        images: Vec<(String, Vec<u8>)>,
        extras: Vec<(String, Vec<u8>)>,
    ) -> bool {
        self.add_captured(Captured::Image { images, extras })
    }

    #[cfg(test)]
    pub fn add_files(
        &mut self,
        uri_list: &[u8],
        cut: bool,
        extra_formats: Vec<(String, Vec<u8>)>,
    ) -> bool {
        self.add_captured(Captured::Files {
            uri_list: uri_list.to_vec(),
            cut,
            extras: extra_formats,
        })
    }
    pub fn touch(&mut self, idx: usize) {
        if idx < self.items.len() {
            let pinned = self.items[idx].pinned;
            self.items[idx].time = now_secs_f64().max(self.newest_time() + 1e-6);
            self.sort_items();
            if self.persist_unpinned || pinned {
                self.dirty = true;
                self.save();
            }
        }
    }

    pub fn can_pin(&self) -> bool {
        self.items.iter().filter(|i| i.pinned).count() < self.max_pinned
    }

    pub fn has_unpinned(&self) -> bool {
        self.items.iter().any(|i| !i.pinned)
    }

    pub fn pin_index(&mut self, idx: usize, want: bool) -> Result<(), String> {
        if idx >= self.items.len() {
            return Err("no such item".into());
        }
        if want && !self.items[idx].pinned && !self.can_pin() {
            return Err("pinned limit reached".into());
        }
        let id = self.items[idx].id.clone();
        if want && self.ram_payloads.contains_key(&id) {
            // Materialize RAM-only item to disk when explicitly pinned by the user.
            let payload = self.ram_payloads.remove(&id).unwrap_or_default();
            let thumb = self.ram_thumbs.remove(&id);
            let mut item = self.items[idx].clone();
            if !self.write_item_to_disk(&mut item, payload, thumb.as_deref()) {
                return Err("could not persist pinned item".into());
            }
            self.items[idx] = item;
        } else if !want && !self.persist_unpinned && !self.ram_payloads.contains_key(&id) {
            // Unpinning while persistence is off: move payload to RAM and remove disk copy.
            let payload = self.read_formats(&self.items[idx]);
            self.ram_payloads.insert(id.clone(), payload);
            if let Some(dir) = self.item_dir(&id) {
                let _ = fs::remove_dir_all(dir);
            }
        }
        self.items[idx].pinned = want;
        self.trim();
        self.dirty = true;
        self.save();
        Ok(())
    }

    /// Delete an unpinned item by index. Refuses pinned items (returning `false`) so pinned
    /// entries cannot be dropped without explicit confirmation via [`Self::delete_index_confirmed`].
    pub fn delete_index(&mut self, idx: usize) -> bool {
        self.delete_index_inner(idx, false)
    }

    /// Delete an item by index, including pinned items after explicit user confirmation.
    pub fn delete_index_confirmed(&mut self, idx: usize) -> bool {
        self.delete_index_inner(idx, true)
    }

    fn delete_index_inner(&mut self, idx: usize, allow_pinned: bool) -> bool {
        let Some(item) = self.items.get(idx) else {
            return false;
        };
        if item.pinned && !allow_pinned {
            return false;
        }
        let it = self.items.remove(idx);
        self.ram_payloads.remove(&it.id);
        self.ram_thumbs.remove(&it.id);
        let dir = self.item_dir(&it.id);
        if self.persist_unpinned || it.pinned {
            // The index stops naming the item first; its files go right after.
            if let Some(dir) = dir {
                self.retire(dir);
            }
            self.dirty = true;
            self.save();
        } else if let Some(dir) = dir {
            let _ = fs::remove_dir_all(dir);
        }
        true
    }

    /// Move all unpinned items into `cleared/<batch>/` so `restore_cleared()` can recover them.
    /// When `persist_unpinned == false`, never writes unpinned items to `cleared/` on disk.
    pub fn clear_unpinned(&mut self) -> usize {
        if !self.persist_unpinned {
            return self.delete_unpinned_outright();
        }
        let mut gone = Vec::new();
        let mut kept = Vec::new();
        for it in self.items.drain(..) {
            if it.pinned {
                kept.push(it);
            } else {
                gone.push(it);
            }
        }
        self.items = kept;
        if gone.is_empty() {
            return 0;
        }
        let cleared_root = self.root.join("cleared");
        let stamp = format!("{:016x}-{}", (now_secs_f64() * 1000.0) as u64, new_item_id());
        let batch_dir = cleared_root.join(&stamp);
        let mut moved = Vec::new();
        if fs::create_dir_all(&batch_dir).is_ok() {
            let _ = fs::set_permissions(&cleared_root, fs::Permissions::from_mode(0o700));
            let _ = fs::set_permissions(&batch_dir, fs::Permissions::from_mode(0o700));
            for it in &gone {
                if let Some(src) = self.item_dir(&it.id) {
                    let dst = batch_dir.join(&it.id);
                    if fs::rename(&src, &dst).is_ok() {
                        moved.push(it.to_json());
                    } else {
                        let _ = fs::remove_dir_all(&src);
                    }
                }
            }
            let meta = json!({
                "cleared": now_secs_f64(),
                "items": moved,
            });
            let tmp = batch_dir.join("items.json.tmp");
            if let Ok(bytes) = serde_json::to_vec(&meta) {
                if write_private_bytes(&tmp, &bytes).is_ok() {
                    let _ = fs::rename(&tmp, batch_dir.join("items.json"));
                }
            }
        } else {
            for it in &gone {
                if let Some(src) = self.item_dir(&it.id) {
                    let _ = fs::remove_dir_all(&src);
                }
            }
        }
        self.dirty = true;
        self.prune_cleared();
        self.save();
        gone.len()
    }

    /// Permanently delete all unpinned items and any `cleared/` batches without saving a restore copy.
    pub fn delete_unpinned_outright(&mut self) -> usize {
        let mut removed = 0usize;
        let mut kept = Vec::new();
        for it in std::mem::take(&mut self.items) {
            if it.pinned {
                kept.push(it);
            } else {
                self.ram_payloads.remove(&it.id);
                self.ram_thumbs.remove(&it.id);
                if let Some(dir) = self.item_dir(&it.id) {
                    let _ = fs::remove_dir_all(dir);
                }
                removed += 1;
            }
        }
        self.items = kept;
        let cleared_root = self.root.join("cleared");
        let cleared_existed = cleared_root.exists();
        if cleared_existed {
            let _ = fs::remove_dir_all(&cleared_root);
        }
        if removed > 0 || cleared_existed {
            self.dirty = true;
            self.save();
        }
        removed
    }

    pub fn cleared_batches(&self) -> Vec<ClearedBatch> {
        let root = self.root.join("cleared");
        let Ok(rd) = fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        names.reverse();
        let mut out = Vec::new();
        for p in names {
            let Ok(raw) = fs::read_to_string(p.join("items.json")) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let count = val
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let cleared_at = val.get("cleared").and_then(Value::as_f64).unwrap_or(0.0);
            out.push(ClearedBatch {
                path: p,
                count,
                cleared_at,
            });
        }
        out.sort_by(|a, b| {
            b.cleared_at
                .partial_cmp(&a.cleared_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    pub fn is_restorable(&self) -> bool {
        self.cleared_batches()
            .first()
            .is_some_and(|b| b.count > 0 && b.cleared_at > now_secs_f64() - RESTORE_WINDOW_SECS)
    }

    pub fn restore_cleared(&mut self) -> usize {
        self.prune_cleared();
        let batches = self.cleared_batches();
        let Some(newest) = batches.first() else {
            return 0;
        };
        if newest.count == 0 || newest.cleared_at <= now_secs_f64() - RESTORE_WINDOW_SECS {
            let _ = fs::remove_dir_all(&newest.path);
            return 0;
        }
        let Ok(raw) = fs::read_to_string(newest.path.join("items.json")) else {
            return 0;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return 0;
        };
        let Some(arr) = val.get("items").and_then(Value::as_array) else {
            return 0;
        };
        let have_ids: HashSet<String> = self.items.iter().map(|i| i.id.clone()).collect();
        let have_keys: HashSet<String> = self
            .items
            .iter()
            .filter(|i| !i.key.is_empty())
            .map(|i| i.key.clone())
            .collect();
        let mut back = 0usize;
        for d in arr {
            let Some(obj) = d.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !valid_id(id) || have_ids.contains(id) {
                continue;
            }
            let key = obj
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !key.is_empty() && have_keys.contains(&key) {
                continue;
            }
            let Some(kind) = obj
                .get("kind")
                .and_then(Value::as_str)
                .and_then(ItemKind::parse)
            else {
                continue;
            };
            let src = newest.path.join(id);
            let Some(dst) = self.item_dir(id) else {
                continue;
            };
            if !src.is_dir() || fs::rename(&src, &dst).is_err() {
                continue;
            }
            let mut formats = Vec::new();
            if let Some(fa) = obj.get("formats").and_then(Value::as_array) {
                for f in fa {
                    if let Some(a) = f.as_array() {
                        if a.len() >= 3 {
                            if let (Some(m), Some(n), Some(sz)) =
                                (a[0].as_str(), a[1].as_str(), a[2].as_u64())
                            {
                                if valid_data_name(n) {
                                    formats.push((m.to_string(), n.to_string(), sz as usize));
                                }
                            }
                        }
                    }
                }
            }
            let files: Vec<String> = obj
                .get("files")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            self.items.push(ClipItem {
                id: id.to_string(),
                time: obj.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                pinned: false,
                kind,
                preview: obj
                    .get("preview")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                formats,
                files,
                cut: obj.get("cut").and_then(Value::as_bool).unwrap_or(false),
                w: obj.get("w").and_then(Value::as_u64).unwrap_or(0) as u32,
                h: obj.get("h").and_then(Value::as_u64).unwrap_or(0) as u32,
                key,
                size: obj.get("size").and_then(Value::as_u64).unwrap_or(0) as usize,
                thumb: obj
                    .get("thumb")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                file: obj
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
            back += 1;
        }
        let _ = fs::remove_dir_all(&newest.path);
        self.sort_items();
        self.trim();
        self.dirty = true;
        self.save();
        back
    }

    fn prune_cleared(&self) {
        let cutoff = now_secs_f64() - RESTORE_WINDOW_SECS;
        for (n, batch) in self.cleared_batches().into_iter().enumerate() {
            if n >= CLEARED_KEEP || batch.cleared_at <= cutoff || batch.count == 0 {
                let _ = fs::remove_dir_all(&batch.path);
            }
        }
    }

    pub fn trim(&mut self) {
        let dp = self.data_path();
        let mut unpinned_count = 0usize;
        let mut unpinned_bytes = 0usize;
        let newest_id = self.items.first().map(|i| i.id.clone());
        let mut keep = Vec::with_capacity(self.items.len());
        let mut gone = Vec::new();
        for it in self.items.drain(..) {
            if it.pinned {
                keep.push(it);
            } else {
                unpinned_count += 1;
                unpinned_bytes = unpinned_bytes.saturating_add(it.size);
                let is_newest = newest_id.as_deref() == Some(it.id.as_str());
                if is_newest
                    || (unpinned_count <= self.max_recent && unpinned_bytes <= self.budget_bytes)
                {
                    keep.push(it);
                } else {
                    self.ram_payloads.remove(&it.id);
                    self.ram_thumbs.remove(&it.id);
                    if valid_id(&it.id) {
                        gone.push(dp.join(&it.id));
                    }
                }
            }
        }
        self.items = keep;
        for p in gone {
            self.retire(p);
        }
    }

    /// Match an image item against a file in Screenshots (mirrors `shotfile.py`).
    pub fn find_screenshot_file(&mut self, idx: usize) -> Option<String> {
        let it = self.items.get(idx)?;
        if it.kind != ItemKind::Image {
            return None;
        }
        if !it.file.is_empty() && Path::new(&it.file).is_file() {
            return Some(it.file.clone());
        }
        let shot_dir = env::var("NFUA_CLIPBOARD_SHOT_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join("Desktop").join("Screenshots"));
        let rd = fs::read_dir(&shot_dir).ok()?;
        let mut cands: Vec<(f64, PathBuf)> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp") {
                continue;
            }
            let mut head = Vec::with_capacity(33);
            if File::open(&p)
                .and_then(|f| std::io::Read::read_to_end(&mut std::io::Read::take(f, 33), &mut head))
                .is_ok()
            {
                if let Some((pw, ph)) = png_dimensions(&head) {
                    if it.w > 0 && (pw != it.w || ph != it.h) {
                        continue;
                    }
                }
            }
            let mt = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            cands.push(((mt - it.time).abs(), p));
        }
        if cands.is_empty() {
            return None;
        }
        cands.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let item_formats = self.read_formats(it);
        let (_, item_img_bytes) = item_formats.iter().find(|(m, _)| m.starts_with("image/"))?;
        // Both pictures may be decoded at once: each gets half of the budget.
        let half = DECODE_BUDGET / 2;
        let item_rgba = decode_png_rgba(item_img_bytes, half);
        for (_, cand) in cands.into_iter().take(12) {
            let Ok(cand_bytes) = fs::read(&cand) else {
                continue;
            };
            let matched = if cand_bytes == *item_img_bytes {
                true
            } else if let (Some(ref a), Some(b)) = (&item_rgba, decode_png_rgba(&cand_bytes, half)) {
                a.0 == b.0 && a.1 == b.1 && a.2 == b.2
            } else {
                false
            };
            if matched {
                let s = cand.to_string_lossy().into_owned();
                if let Some(slot) = self.items.get_mut(idx) {
                    slot.file = s.clone();
                }
                self.dirty = true;
                self.save();
                return Some(s);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png(w: u32, h: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut buf, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wtr = enc.write_header().expect("png header");
            let mut px = vec![0u8; (w as usize) * (h as usize) * 4];
            for c in px.as_chunks_mut::<4>().0 {
                c[0] = r;
                c[1] = g;
                c[2] = b;
                c[3] = 255;
            }
            wtr.write_image_data(&px).expect("png data");
        }
        buf
    }

    #[test]
    fn test_store_text_image_files_clear_and_restore() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 16);

        assert!(st.add_text("Hello world"));
        assert!(st.add_text("Привіт Київ — є і ї ґ"));
        assert!(st.add_text("Hello world")); // dedup moves to top
        assert_eq!(st.items.len(), 2);
        assert_eq!(st.items[0].preview, "Hello world");

        let png = make_png(800, 400, 43, 157, 244);
        assert!(st.add_image_png(&png));
        assert_eq!(st.items[0].kind, ItemKind::Image);
        assert_eq!(st.items[0].w, 800);
        assert_eq!(st.items[0].h, 400);
        assert_eq!(st.items[0].preview, "800 x 400");
        assert_eq!(st.items[0].thumb, "thumb.png");
        let tp = st.thumb_path(&st.items[0]).expect("thumb path");
        assert!(tp.is_file());
        let (tw, th) = png_dimensions(&fs::read(&tp).expect("read thumb")).expect("dims");
        assert!(tw <= THUMB_MAX_W && th <= THUMB_MAX_H);

        let uris = b"file:///tmp/my%20doc.pdf\nfile:///tmp/notes.txt\n";
        assert!(st.add_files(uris, true, Vec::new()));
        assert_eq!(st.items[0].kind, ItemKind::Files);
        assert!(st.items[0].cut);
        assert_eq!(st.items[0].files, vec!["/tmp/my doc.pdf", "/tmp/notes.txt"]);

        // Pin newest item, clear unpinned -> pinned stays, cleared is restorable!
        assert!(st.pin_index(0, true).is_ok());
        assert_eq!(st.clear_unpinned(), 3);
        assert_eq!(st.items.len(), 1);
        assert!(st.is_restorable());
        assert_eq!(st.restore_cleared(), 3);
        assert_eq!(st.items.len(), 4);

        // Reload from disk verifies 100% compatibility
        let st2 = ClipStore::open(dir.clone(), 5, 10, 16);
        assert_eq!(st2.items.len(), 4);
        assert!(st2.items.iter().any(|i| i.kind == ItemKind::Image && i.w == 800));
        assert!(st2.items.iter().any(|i| i.kind == ItemKind::Files && i.cut));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_index_recovers_from_bak() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-bak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 16);
        assert!(st.add_text("First item"));
        assert!(st.add_text("Second item"));
        // Corrupt index.json -> load recovers from .bak
        fs::write(dir.join("index.json"), b"{not json").expect("corrupt write");
        let st2 = ClipStore::open(dir.clone(), 5, 10, 16);
        assert_eq!(st2.recovered, "backup");
        assert!(!st2.items.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_same_content_again_keeps_the_newest_formats() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-renew-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 64);
        assert!(st.add_text("abc"));
        assert!(st.add_text_with("abc", vec![("text/html".into(), b"<b>abc</b>".to_vec())]));
        assert_eq!(st.items.len(), 1);
        let st2 = ClipStore::open(dir.clone(), 5, 10, 64);
        let fmts = st2.read_formats(&st2.items[0]);
        assert_eq!(
            fmts,
            vec![
                ("text/plain".to_string(), b"abc".to_vec()),
                ("text/html".to_string(), b"<b>abc</b>".to_vec()),
            ]
        );
        // The replaced file is gone.
        let left = fs::read_dir(st2.item_dir(&st2.items[0].id).expect("dir")).expect("read").count();
        assert_eq!(left, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pictures_differing_in_one_pixel_are_two_items() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-pix-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 64);
        let (w, h) = (2000u32, 1000u32);
        let shot = |v: u8| {
            let mut px = vec![200u8; (w * h * 4) as usize];
            px[4 * 777] = v;
            let mut buf = Vec::new();
            let mut enc = png::Encoder::new(&mut buf, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().expect("header");
            wr.write_image_data(&px).expect("data");
            drop(wr);
            buf
        };
        assert!(st.add_image_png(&shot(200)));
        assert!(st.add_image_png(&shot(201)));
        assert_eq!(st.items.len(), 2);
        assert_eq!(st.read_formats(&st.items[0])[0].1, shot(201));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_spare_picture_formats_live_only_on_the_newest_item() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-spare-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 64);
        let png = make_png(40, 30, 1, 2, 3);
        let mut bmp = b"BM".to_vec();
        bmp.extend([0u8; 12]);
        for v in [40u32, 40, (-30i32) as u32] {
            bmp.extend(v.to_le_bytes());
        }
        assert!(st.add_image(
            vec![("image/png".into(), png.clone()), ("image/bmp".into(), bmp.clone())],
            vec![("text/html".into(), b"<img>".to_vec())],
        ));
        assert_eq!(st.items[0].formats.len(), 3);
        assert!(st.add_text("next"));
        let pic = &st.items[1];
        let mimes: Vec<&str> = pic.formats.iter().map(|(m, _, _)| m.as_str()).collect();
        assert_eq!(mimes, ["image/png", "text/html"]);
        assert_eq!(pic.size, png.len() + 5);
        assert_eq!(st.read_formats(pic)[0].1, png);
        // Still complete after a reload.
        assert_eq!(ClipStore::open(dir.clone(), 5, 10, 64).items.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_image_dimensions_and_caps() {
        assert_eq!(image_dimensions(&make_png(12, 34, 0, 0, 0)), Some((12, 34)));
        assert_eq!(
            image_dimensions(b"\xff\xd8\xff\xe0\x00\x04ab\xff\xc2\x00\x11\x08\x00\x05\x00\x09"),
            Some((9, 5))
        );
        assert_eq!(
            image_dimensions(b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f\x8f\xc1\x4a\x00"),
            Some((400, 300))
        );
        for bad in [&b""[..], b"BM", b"\xff\xd8", b"\xff\xd8\xff", b"RIFF", b"hello world, no picture"] {
            assert_eq!(image_dimensions(bad), None, "{bad:?}");
        }

        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 256);
        let mut huge = make_png(4, 4, 9, 9, 9);
        huge.resize(IMAGE_CAP, 0);
        assert!(st.add_image_png(&huge), "64 MB is accepted");
        huge.push(0);
        assert!(!st.add_image_png(&huge), "more is not");
        assert!(!st.add_image_png(b"not a picture at all, just text"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cleared_pruning_restore_window_persistence_bak_and_permissions() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 64);

        // 1. Add secret + keep item, verify 0600 permissions on store files
        assert!(st.add_text("secret-to-delete"));
        assert!(st.add_text("keep-me"));
        assert!(st.add_image_png(&make_png(16, 16, 1, 2, 3)));
        for p in [dir.join("index.json"), dir.join("index.json.bak")] {
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{p:?} mode {mode:o}");
        }
        for it in &st.items {
            let idir = st.item_dir(&it.id).unwrap();
            for ent in fs::read_dir(idir).unwrap().flatten() {
                let mode = ent.metadata().unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{:?} mode {mode:o}", ent.path());
            }
        }

        // 2. Delete updates index.json AND index.json.bak immediately (secret is purged from .bak too)
        let del_idx = st
            .items
            .iter()
            .position(|i| i.preview == "secret-to-delete")
            .unwrap();
        st.delete_index(del_idx);
        let bak_txt = fs::read_to_string(dir.join("index.json.bak")).unwrap();
        assert!(
            !bak_txt.contains("secret-to-delete"),
            "deleted item leaked into index.json.bak: {bak_txt}"
        );

        // 3. Clear creates 0600 items.json & refreshes index.json.bak immediately
        assert!(st.pin_index(0, true).is_ok()); // pin image
        assert_eq!(st.clear_unpinned(), 1);
        let bak_after_clear = fs::read_to_string(dir.join("index.json.bak")).unwrap();
        assert!(!bak_after_clear.contains("keep-me"));
        let batches = st.cleared_batches();
        assert_eq!(batches.len(), 1);
        let bmode = fs::metadata(batches[0].path.join("items.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(bmode, 0o600);

        // 4. Expired cleared batch (> 1h) cannot be restored AND is pruned on open()
        assert!((CLEARED_DAYS * 86400.0 - RESTORE_WINDOW_SECS).abs() < 1e-6);
        let old_json = batches[0].path.join("items.json");
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&old_json).unwrap()).unwrap();
        doc["cleared"] = json!(now_secs_f64() - RESTORE_WINDOW_SECS - 120.0);
        write_private_bytes(&old_json, &serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(!st.is_restorable());
        assert_eq!(st.restore_cleared(), 0);
        assert!(st.cleared_batches().is_empty());

        // Add another aged batch on disk and verify ClipStore::open() prunes it
        assert!(st.add_text("temp-item"));
        assert_eq!(st.clear_unpinned(), 1);
        let b2 = &st.cleared_batches()[0];
        let j2 = b2.path.join("items.json");
        let mut doc2: Value = serde_json::from_str(&fs::read_to_string(&j2).unwrap()).unwrap();
        doc2["cleared"] = json!(now_secs_f64() - RESTORE_WINDOW_SECS - 30.0);
        write_private_bytes(&j2, &serde_json::to_vec(&doc2).unwrap()).unwrap();
        let mut st_reopen = ClipStore::open(dir.clone(), 10, 10, 64);
        assert!(st_reopen.cleared_batches().is_empty(), "open() must prune stale cleared/");

        // 5. delete_unpinned_outright drops unpinned items + cleared/ without backup copies
        assert!(st_reopen.add_text("ephemeral-secret"));
        assert_eq!(st_reopen.delete_unpinned_outright(), 1);
        assert_eq!(st_reopen.items.len(), 1); // only pinned image stays
        assert!(!dir.join("cleared").exists());
        assert!(!fs::read_to_string(dir.join("index.json.bak"))
            .unwrap()
            .contains("ephemeral-secret"));

        // 6. Pinned items are protected from unconfirmed delete_index; confirmed delete removes them
        assert!(
            !st_reopen.delete_index(0),
            "pinned item must not be deleted without confirmation"
        );
        assert_eq!(st_reopen.items.len(), 1);
        assert!(st_reopen.delete_index_confirmed(0));
        assert!(st_reopen.items.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistence_false_keeps_unpinned_items_strictly_in_ram() {
        let dir = env::temp_dir().join(format!("nfua-clip-ramonly-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 64);
        st.set_persist_unpinned(false);

        assert!(st.add_text("ram-only-secret-123"));
        assert_eq!(st.items.len(), 1);
        assert_eq!(st.read_plain_text(&st.items[0]).as_deref(), Some("ram-only-secret-123"));
        // Zero unpinned data/<id> or index.json entries on disk!
        let data_entries = fs::read_dir(dir.join("data")).unwrap().count();
        assert_eq!(data_entries, 0, "unpinned items must never be written to data/");
        if let Ok(raw) = fs::read_to_string(dir.join("index.json")) {
            assert!(!raw.contains("ram-only-secret-123"));
        }

        // clear_unpinned must NOT create cleared/ when persistence is false.
        assert_eq!(st.clear_unpinned(), 1);
        assert!(!dir.join("cleared").exists());

        // Pinning materializes the item onto disk; unpinning removes it from disk again.
        assert!(st.add_text("pin-me-secret"));
        st.pin_index(0, true).unwrap();
        assert_eq!(fs::read_dir(dir.join("data")).unwrap().count(), 1);
        assert!(fs::read_to_string(dir.join("index.json"))
            .unwrap()
            .contains("pin-me-secret"));

        st.pin_index(0, false).unwrap();
        assert_eq!(fs::read_dir(dir.join("data")).unwrap().count(), 0);
        assert!(!fs::read_to_string(dir.join("index.json"))
            .unwrap()
            .contains("pin-me-secret"));
        assert_eq!(st.read_plain_text(&st.items[0]).as_deref(), Some("pin-me-secret"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Largest single allocation made on the current thread while `f` runs.
    mod alloc_probe {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            static LARGEST: Cell<usize> = const { Cell::new(0) };
        }

        struct Probe;

        fn note(n: usize) {
            let _ = LARGEST.try_with(|c| {
                if n > c.get() {
                    c.set(n);
                }
            });
        }

        // SAFETY: every call is passed straight to the system allocator.
        unsafe impl GlobalAlloc for Probe {
            unsafe fn alloc(&self, l: Layout) -> *mut u8 {
                note(l.size());
                unsafe { System.alloc(l) }
            }
            unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
                note(l.size());
                unsafe { System.alloc_zeroed(l) }
            }
            unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
                note(new);
                unsafe { System.realloc(p, l, new) }
            }
            unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
                unsafe { System.dealloc(p, l) }
            }
        }

        #[global_allocator]
        static GLOBAL: Probe = Probe;

        pub fn largest_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
            LARGEST.with(|c| c.set(0));
            let out = f();
            (out, LARGEST.with(Cell::get))
        }
    }

    /// A valid 1-bit grayscale PNG of `w x h` zero pixels: tiny on disk, huge once decoded.
    fn bomb_png(w: u32, h: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut buf, w, h);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::One);
            enc.set_compression(png::Compression::Best);
            let mut wtr = enc.write_header().expect("png header");
            let mut stream = wtr.stream_writer().expect("stream");
            let row = vec![0u8; w.div_ceil(8) as usize];
            for _ in 0..h {
                stream.write_all(&row).expect("row");
            }
            stream.finish().expect("finish");
        }
        buf
    }

    /// Signature plus an `IHDR` chunk (the CRC is not looked at before decoding).
    fn ihdr(w: u32, h: u32, depth: u8, color: u8) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        b.extend_from_slice(&13u32.to_be_bytes());
        b.extend_from_slice(b"IHDR");
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[depth, color, 0, 0, 0]);
        b.extend_from_slice(&[0; 4]);
        b
    }

    #[test]
    fn test_decompression_bomb_is_rejected_before_any_large_allocation() {
        let bomb = bomb_png(16384, 16384);
        assert!(bomb.len() < 256 << 10, "the bomb is small: {} bytes", bomb.len());
        assert_eq!(png_dimensions(&bomb), Some((16384, 16384)));
        assert!(!png_preview_fits(&bomb, 0));

        let (rgba, largest) = alloc_probe::largest_during(|| decode_png_rgba(&bomb, 0));
        assert!(rgba.is_none());
        assert!(largest < 64 << 10, "decode allocated {largest} bytes");
        let (thumb, largest) = alloc_probe::largest_during(|| decode_png_thumb(&bomb));
        assert!(thumb.is_none());
        assert!(largest < 64 << 10, "thumb decode allocated {largest} bytes");
        let (built, largest) = alloc_probe::largest_during(|| {
            build_item(Captured::Image {
                images: vec![("image/png".into(), bomb.clone())],
                extras: Vec::new(),
            })
        });
        assert!(largest <= bomb.len() + (64 << 10), "item build allocated {largest} bytes");
        // The picture itself is kept (it pastes fine elsewhere); only the preview is skipped.
        let (item, payload, thumb) = built.expect("item");
        assert_eq!((item.w, item.h), (16384, 16384));
        assert!(thumb.is_none());
        assert_eq!(payload[0].1, bomb);

        // In the store: recorded, no thumbnail, nothing big decoded when the card is drawn.
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-bomb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 64);
        assert!(st.add_image_png(&bomb));
        assert!(st.items[0].thumb.is_empty());
        assert!(st.thumb_bytes(&st.items[0]).is_none());
        let (src, largest) = alloc_probe::largest_during(|| st.preview_source(&st.items[0]));
        assert!(src.is_none());
        assert!(largest < 64 << 10, "preview lookup allocated {largest} bytes");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_decode_budget_counts_every_buffer_from_the_header() {
        // A lossless 4K screenshot gets its preview, an 8K one does not.
        let k4 = png_header(&ihdr(3840, 2160, 8, 6)).expect("4k");
        let cost = png_decode_cost(&k4, 12 << 20, THUMB_SCRATCH).expect("cost");
        assert!(cost <= DECODE_BUDGET, "{cost}");
        assert!(cost >= 3840 * 2160 * 4 + (12 << 20));
        let k8 = png_header(&ihdr(7680, 4320, 8, 2)).expect("8k");
        assert!(png_decode_cost(&k8, 1 << 20, THUMB_SCRATCH).expect("cost") > DECODE_BUDGET);
        // Non-RGBA pictures pay for their decoded rows as well as the RGBA output.
        let gray = png_header(&ihdr(4000, 4000, 8, 0)).expect("gray");
        let rgba = png_header(&ihdr(4000, 4000, 8, 6)).expect("rgba");
        assert_eq!(
            png_decode_cost(&gray, 0, 0).unwrap() - png_decode_cost(&rgba, 0, 0).unwrap()
                + (png_line_bytes(&rgba).unwrap() - png_line_bytes(&gray).unwrap()) * 2,
            4000 * 4000
        );
        // Dimensions that overflow, and malformed headers, never pass.
        let huge = png_header(&ihdr(i32::MAX as u32, i32::MAX as u32, 16, 6)).expect("huge");
        assert!(png_decode_cost(&huge, 0, 0).is_none_or(|c| c > DECODE_BUDGET));
        assert!(png_header(&ihdr(0, 10, 8, 6)).is_none());
        assert!(png_header(&ihdr(10, 10, 3, 2)).is_none());
        assert!(png_header(&ihdr(10, 10, 8, 7)).is_none());
        assert!(png_header(&ihdr(u32::MAX, 10, 8, 6)).is_none());
        // A real picture under the budget still decodes, straight into its RGBA buffer.
        let small = make_png(300, 200, 1, 2, 3);
        let (w, h, px) = decode_png_rgba(&small, 0).expect("decode");
        assert_eq!((w, h, px.len()), (300, 200, 300 * 200 * 4));
        assert_eq!(&px[..4], &[1, 2, 3, 255]);
    }

    #[test]
    fn test_payload_is_on_disk_before_the_index_names_it() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-store-stage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 5, 10, 64);
        // Index writes go to a queue, as on the worker thread.
        let queued: std::rc::Rc<std::cell::RefCell<Vec<IndexWrite>>> = Default::default();
        let q = queued.clone();
        st.set_index_sink(Some(Box::new(move |w| q.borrow_mut().push(w))));

        let p = prepare_item(
            Captured::Text {
                text: "first".into(),
                extras: Vec::new(),
            },
            &st.data_path(),
            true,
        )
        .expect("prepared");
        let id = p.item.id.clone();
        // Staged: complete and in place, no `.part` left, before the store even knows it.
        let item_dir = dir.join("data").join(&id);
        assert_eq!(fs::read(item_dir.join("f0")).unwrap(), b"first");
        assert!(!dir.join("data").join(format!("{id}.part")).exists());
        assert!(queued.borrow().is_empty());
        assert!(st.commit(p));
        assert_eq!(queued.borrow().len(), 1);
        assert!(String::from_utf8_lossy(&queued.borrow()[0].bytes).contains(&id));

        // The same text again replaces the item; the old folder goes only after that index.
        assert!(st.add_text("first"));
        assert_eq!(st.items.len(), 1);
        assert_ne!(st.items[0].id, id);
        assert!(item_dir.exists(), "removed before the index stopped naming it");
        let last = queued.borrow_mut().pop().expect("second index");
        assert_eq!(last.then_remove, vec![item_dir.clone()]);
        assert!(!String::from_utf8_lossy(&last.bytes).contains(&id));
        assert!(publish_index(last));
        assert!(!item_dir.exists());

        // Deleting works the same way.
        let new_dir = dir.join("data").join(&st.items[0].id);
        assert!(st.delete_index(0));
        assert!(new_dir.exists());
        let del = queued.borrow_mut().pop().expect("delete index");
        assert!(publish_index(del));
        assert!(!new_dir.exists());
        let on_disk: Value = serde_json::from_slice(&fs::read(dir.join("index.json")).unwrap()).unwrap();
        assert_eq!(on_disk["items"].as_array().map(Vec::len), Some(0));
        let _ = fs::remove_dir_all(&dir);
    }
}
