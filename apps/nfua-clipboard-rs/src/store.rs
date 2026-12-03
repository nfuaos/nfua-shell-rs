//! Persistent clipboard history store 100% disk-format compatible with
//! `nfua-clipboard/store.py` (`~/.local/share/nfua/clipboard/`).
//!
//! Layout:
//! - `index.json` (+ atomic `index.json.bak` backup, version 1)
//! - `data/<id>/f<n>` (raw MIME bytes per format)
//! - `data/<id>/thumb.png` (scaled thumbnail PNG for image items, max 640x240 px)
//! - `cleared/<timestamp>-<hex>/items.json` + moved item dirs for 1-hour Restore

use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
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
pub const CLEARED_DAYS: f64 = 7.0;
pub const RESTORE_WINDOW_SECS: f64 = 3600.0;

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
    seq: u64,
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
        } else if let Some(idx) = rest.find('/') {
            &rest[idx..]
        } else {
            return None;
        };
        out.push(percent_decode(path_part));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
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

/// Decode a PNG buffer into `(width, height, rgba8_bytes)`.
pub fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let buf_size = reader.output_buffer_size();
    if buf_size > 64 << 20 {
        return None;
    }
    let mut raw = vec![0u8; buf_size];
    let info = reader.next_frame(&mut raw).ok()?;
    let w = info.width;
    let h = info.height;
    let src = &raw[..info.buffer_size()];
    let mut rgba = vec![0u8; (w as usize).saturating_mul(h as usize).saturating_mul(4)];
    match info.color_type {
        png::ColorType::Rgba => {
            let n = rgba.len();
            if src.len() >= n {
                rgba.copy_from_slice(&src[..n]);
            } else {
                return None;
            }
        }
        png::ColorType::Rgb => {
            for (d, s) in rgba.chunks_exact_mut(4).zip(src.chunks_exact(3)) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for (d, s) in rgba.chunks_exact_mut(4).zip(src.chunks_exact(2)) {
                d[0] = s[0];
                d[1] = s[0];
                d[2] = s[0];
                d[3] = s[1];
            }
        }
        png::ColorType::Grayscale => {
            for (d, &g) in rgba.chunks_exact_mut(4).zip(src.iter()) {
                d[0] = g;
                d[1] = g;
                d[2] = g;
                d[3] = 255;
            }
        }
        png::ColorType::Indexed => return None,
    }
    Some((w, h, rgba))
}

/// Decode a PNG file into a BGRA `DecodedThumb` ready for `ShmSurface::blit_bgra_scaled`.
pub fn decode_png_thumb(bytes: &[u8]) -> Option<DecodedThumb> {
    let (w, h, rgba) = decode_png_rgba(bytes)?;
    let mut bgra = vec![0u8; rgba.len()];
    let mut has_alpha = false;
    for (d, s) in bgra.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
        if s[3] < 255 {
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
fn build_thumbnail_png(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>, String)> {
    let (sw, sh, rgba) = decode_png_rgba(png_bytes)?;
    // The identity is every pixel: two large screenshots can shrink to the same thumbnail.
    let pix_hash = content_hash(format!("image{sw}x{sh}").as_bytes(), &rgba);
    let (tw, th, scaled) = if sw > THUMB_MAX_W || sh > THUMB_MAX_H {
        let sx = THUMB_MAX_W as f64 / sw as f64;
        let sy = THUMB_MAX_H as f64 / sh as f64;
        let k = sx.min(sy);
        let dw = ((sw as f64 * k).round() as u32).max(1);
        let dh = ((sh as f64 * k).round() as u32).max(1);
        let out = box_downscale_rgba(&rgba, sw, sh, dw, dh);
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
            seq: 1,
        };
        st.load();
        st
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
        if item.thumb.is_empty() || !valid_data_name(&item.thumb) {
            return None;
        }
        Some(self.item_dir(&item.id)?.join(&item.thumb))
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

    fn backup_valid_index(&self) {
        let idx = self.index_path();
        let Ok(raw) = fs::read(&idx) else {
            return;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
            return;
        };
        if !val.get("items").is_some_and(Value::is_array) {
            return;
        }
        let bak = self.root.join("index.json.bak");
        let bak_tmp = self.root.join(format!("index.json.bak.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&bak_tmp);
        if fs::hard_link(&idx, &bak_tmp).is_ok() {
            let _ = fs::rename(&bak_tmp, &bak);
            return;
        }
        if let Ok(mut f) = File::create(&bak_tmp) {
            if f.write_all(&raw).is_ok() && f.sync_all().is_ok() {
                let _ = fs::rename(&bak_tmp, &bak);
            } else {
                let _ = fs::remove_file(&bak_tmp);
            }
        }
    }

    pub fn save(&mut self) {
        let _ = fs::create_dir_all(self.data_path());
        self.backup_valid_index();
        let doc = json!({
            "version": INDEX_VERSION,
            "items": self.items.iter().map(ClipItem::to_json).collect::<Vec<_>>(),
        });
        let idx = self.index_path();
        let tmp = self.root.join(format!("index.json.tmp.{}", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec(&doc) {
            if let Ok(mut f) = File::create(&tmp) {
                if f.write_all(&bytes).is_ok() && f.sync_all().is_ok() {
                    if fs::rename(&tmp, &idx).is_ok() {
                        self.dirty = false;
                        return;
                    }
                }
            }
            let _ = fs::remove_file(&tmp);
        }
    }

    fn next_id(&mut self) -> String {
        self.seq = self.seq.wrapping_add(1);
        let ms = (now_secs_f64() * 1000.0) as u64;
        let mix = (self.seq ^ (u64::from(std::process::id()) << 8)) & 0xffff;
        format!("{:012x}{:04x}", ms & 0xffff_ffff_ffff, mix)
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

    /// The same content was copied again: keep the formats of the newest copy (the same text may
    /// now come with HTML, the same picture from another encoder). New files are written next to
    /// the old ones; the returned old files may go once the index is saved.
    fn renew_payload(&mut self, pos: usize, payload: Vec<(String, Vec<u8>)>) -> Vec<PathBuf> {
        let old = self.items[pos].formats.clone();
        let Some(dir) = self.item_dir(&self.items[pos].id) else {
            return Vec::new();
        };
        let same = old.len() == payload.len()
            && old.iter().zip(&payload).all(|((m, n, sz), (pm, data))| {
                m == pm && *sz == data.len() && fs::read(dir.join(n)).is_ok_and(|b| b == *data)
            });
        if same {
            return Vec::new();
        }
        let mut free = (0..10_000)
            .map(|n| format!("f{n}"))
            .filter(|n| !old.iter().any(|(_, o, _)| o == n));
        let mut fresh: Vec<(String, String, usize)> = Vec::new();
        for (mime, data) in payload {
            let name = free.next().unwrap_or_default();
            if name.is_empty() || fs::write(dir.join(&name), &data).is_err() {
                let _ = fs::remove_file(dir.join(&name));
                for (_, n, _) in &fresh {
                    let _ = fs::remove_file(dir.join(n));
                }
                return Vec::new();
            }
            fresh.push((mime, name, data.len()));
        }
        let it = &mut self.items[pos];
        it.size = fresh.iter().map(|(_, _, sz)| sz).sum();
        it.formats = fresh;
        old.into_iter()
            .filter(|(_, n, _)| valid_data_name(n))
            .map(|(_, n, _)| dir.join(n))
            .collect()
    }

    /// Only the newest item keeps a picture in several formats; older ones keep the first, so an
    /// uncompressed twin does not eat the history's disk budget.
    fn drop_spare_pictures(&mut self) {
        let data = self.data_path();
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
                if valid_data_name(n) {
                    let _ = fs::remove_file(data.join(&it.id).join(n));
                }
                freed += sz;
                false
            });
            it.size = it.size.saturating_sub(freed);
        }
    }

    fn write_item(
        &mut self,
        mut item: ClipItem,
        payload: Vec<(String, Vec<u8>)>,
        thumb_png: Option<&[u8]>,
    ) -> bool {
        if let Some(pos) = self
            .items
            .iter()
            .position(|existing| !item.key.is_empty() && existing.key == item.key)
        {
            let stale = self.renew_payload(pos, payload);
            let next_t = now_secs_f64().max(self.newest_time() + 1e-6);
            self.items[pos].time = next_t;
            self.sort_items();
            self.drop_spare_pictures();
            self.dirty = true;
            self.save();
            for f in stale {
                let _ = fs::remove_file(f);
            }
            return true;
        }
        let Some(final_dir) = self.item_dir(&item.id) else {
            return false;
        };
        let tmp_dir = self.data_path().join(format!("{}.part", item.id));
        let _ = fs::remove_dir_all(&tmp_dir);
        if fs::create_dir_all(&tmp_dir).is_err() {
            return false;
        }
        let _ = fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o700));
        let mut total = 0usize;
        item.formats.clear();
        for (n, (mime, data)) in payload.into_iter().enumerate() {
            let fname = format!("f{n}");
            if fs::write(tmp_dir.join(&fname), &data).is_err() {
                let _ = fs::remove_dir_all(&tmp_dir);
                return false;
            }
            total = total.saturating_add(data.len());
            item.formats.push((mime, fname, data.len()));
        }
        if let Some(tpng) = thumb_png {
            if fs::write(tmp_dir.join("thumb.png"), tpng).is_ok() {
                item.thumb = "thumb.png".into();
            }
        }
        item.size = total;
        if fs::rename(&tmp_dir, &final_dir).is_err() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return false;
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

    pub fn add_text(&mut self, text: &str) -> bool {
        self.add_text_with(text, Vec::new())
    }

    /// Text plus whatever else the source offered for it (`text/html`, a small picture …).
    pub fn add_text_with(&mut self, text: &str, extras: Vec<(String, Vec<u8>)>) -> bool {
        if text.trim().is_empty() || text.len() > TEXT_CAP {
            return false;
        }
        let raw = text.as_bytes().to_vec();
        let key = content_hash(b"text", &raw);
        let mut payload = vec![("text/plain".to_string(), raw)];
        push_extras(&mut payload, extras);
        let preview: String = text.chars().take(PREVIEW_CHARS).collect();
        let id = self.next_id();
        let item = ClipItem {
            id,
            time: now_secs_f64(),
            pinned: false,
            kind: ItemKind::Text,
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
        };
        self.write_item(item, payload, None)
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
        mut images: Vec<(String, Vec<u8>)>,
        extras: Vec<(String, Vec<u8>)>,
    ) -> bool {
        images.retain(|(_, d)| image_dimensions(d).is_some());
        if images.iter().map(|(_, d)| d.len()).sum::<usize>() > IMAGE_CAP {
            images.truncate(1);
        }
        let Some((mime, first)) = images.first().filter(|(_, d)| d.len() <= IMAGE_CAP) else {
            return false;
        };
        // Formats without a decoder here, and pictures too big to decode, go without a preview.
        let decoded = if mime == "image/png" {
            build_thumbnail_png(first)
        } else {
            None
        };
        let (w, h, thumb_png, key) = match decoded {
            Some((w, h, thumb, key)) => (w, h, Some(thumb), key),
            None => {
                let Some((w, h)) = image_dimensions(first) else {
                    return false;
                };
                (w, h, None, content_hash(mime.as_bytes(), first))
            }
        };
        let mut payload = images;
        push_extras(&mut payload, extras);
        let id = self.next_id();
        let item = ClipItem {
            id,
            time: now_secs_f64(),
            pinned: false,
            kind: ItemKind::Image,
            preview: format!("{w} x {h}"),
            formats: Vec::new(),
            files: Vec::new(),
            cut: false,
            w,
            h,
            key,
            size: 0,
            thumb: String::new(),
            file: String::new(),
        };
        self.write_item(item, payload, thumb_png.as_deref())
    }

    pub fn add_files(
        &mut self,
        uri_list: &[u8],
        cut: bool,
        extra_formats: Vec<(String, Vec<u8>)>,
    ) -> bool {
        let Some(files) = parse_file_urls(uri_list) else {
            return false;
        };
        if uri_list.len() > TEXT_CAP {
            return false;
        }
        let mut key_src = Vec::with_capacity(uri_list.len() + 3);
        key_src.extend_from_slice(uri_list);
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
        let mut payload = vec![("text/uri-list".to_string(), uri_list.to_vec())];
        push_extras(&mut payload, extra_formats);
        let id = self.next_id();
        let item = ClipItem {
            id,
            time: now_secs_f64(),
            pinned: false,
            kind: ItemKind::Files,
            preview,
            formats: Vec::new(),
            files: files.into_iter().take(500).collect(),
            cut,
            w: 0,
            h: 0,
            key,
            size: 0,
            thumb: String::new(),
            file: String::new(),
        };
        self.write_item(item, payload, None)
    }

    pub fn touch(&mut self, idx: usize) {
        if idx < self.items.len() {
            self.items[idx].time = now_secs_f64().max(self.newest_time() + 1e-6);
            self.sort_items();
            self.dirty = true;
            self.save();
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
        self.items[idx].pinned = want;
        self.trim();
        self.dirty = true;
        self.save();
        Ok(())
    }

    pub fn delete_index(&mut self, idx: usize) {
        if idx < self.items.len() {
            let it = self.items.remove(idx);
            if let Some(dir) = self.item_dir(&it.id) {
                let _ = fs::remove_dir_all(dir);
            }
            self.dirty = true;
            self.save();
        }
    }

    /// Move all unpinned items into `cleared/<batch>/` so `restore_cleared()` can recover them.
    pub fn clear_unpinned(&mut self) -> usize {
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
        let stamp = format!("{:016x}-{}", (now_secs_f64() * 1000.0) as u64, self.next_id());
        let batch_dir = cleared_root.join(&stamp);
        let mut moved = Vec::new();
        if fs::create_dir_all(&batch_dir).is_ok() {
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
                if fs::write(&tmp, &bytes).is_ok() {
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
        let batches = self.cleared_batches();
        let Some(newest) = batches.first() else {
            return 0;
        };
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
        let cutoff = now_secs_f64() - CLEARED_DAYS * 86400.0;
        for (n, batch) in self.cleared_batches().into_iter().enumerate() {
            if n >= CLEARED_KEEP || batch.cleared_at < cutoff {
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
                    let _ = fs::remove_dir_all(dp.join(&it.id));
                }
            }
        }
        self.items = keep;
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
            if let Ok(head) = fs::read(&p).map(|b| b.into_iter().take(24).collect::<Vec<_>>()) {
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
        let item_rgba = decode_png_rgba(item_img_bytes);
        for (_, cand) in cands.into_iter().take(12) {
            let Ok(cand_bytes) = fs::read(&cand) else {
                continue;
            };
            let matched = if cand_bytes == *item_img_bytes {
                true
            } else if let (Some(ref a), Some(b)) = (&item_rgba, decode_png_rgba(&cand_bytes)) {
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
            for c in px.chunks_exact_mut(4) {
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
}
