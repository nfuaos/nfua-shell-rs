//! What the status bar says right of the item count, and the facts behind it.
//!
//! Free space and picture dimensions come from the disk, which may be a network share that does not
//! answer. Short-lived threads fetch them; the bar shows them when they arrive.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n::{self, MsgKey};

use crate::fs_ops::{self, DirEntryItem};

pub type Dims = (u32, u32);

// ---------------------------------------------------------------------------
// Picture dimensions from the header
// ---------------------------------------------------------------------------

/// Width and height of a PNG, JPEG, GIF, BMP or WebP file. Reads the header only.
pub fn image_dimensions(path: &Path) -> Option<Dims> {
    // A pipe or device would block the open.
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    // Small buffer: a JPEG is skipped through segment by segment.
    header_dimensions(&mut BufReader::with_capacity(512, File::open(path).ok()?))
}

pub fn header_dimensions<R: Read + Seek>(r: &mut R) -> Option<Dims> {
    let mut head = Vec::with_capacity(32);
    r.by_ref().take(32).read_to_end(&mut head).ok()?;
    let le16 = |at: usize| Some(u32::from(u16::from_le_bytes(head.get(at..at + 2)?.try_into().ok()?)));
    let le24 = |at: usize| Some(le16(at)? | u32::from(*head.get(at + 2)?) << 16);
    let le32 = |at: usize| Some(u32::from_le_bytes(head.get(at..at + 4)?.try_into().ok()?));
    let be32 = |at: usize| le32(at).map(u32::swap_bytes);
    let is = |at: usize, magic: &[u8]| head.get(at..at + magic.len()) == Some(magic);

    let dims = if is(0, b"\x89PNG\r\n\x1a\n") && is(12, b"IHDR") {
        (be32(16)?, be32(20)?)
    } else if is(0, b"GIF87a") || is(0, b"GIF89a") {
        (le16(6)?, le16(8)?)
    } else if is(0, b"BM") {
        match le32(14)? {
            12 => (le16(18)?, le16(20)?),
            // Rows stored from the top have a negative height.
            _ => ((le32(18)? as i32).unsigned_abs(), (le32(22)? as i32).unsigned_abs()),
        }
    } else if is(0, b"RIFF") && is(8, b"WEBP") {
        if is(12, b"VP8X") {
            (le24(24)? + 1, le24(27)? + 1)
        } else if is(12, b"VP8L") && is(20, b"\x2f") {
            let bits = le32(21)?;
            ((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1)
        } else if is(12, b"VP8 ") && is(23, b"\x9d\x01\x2a") {
            (le16(26)? & 0x3fff, le16(28)? & 0x3fff)
        } else {
            return None;
        }
    } else if is(0, b"\xff\xd8") {
        jpeg_dimensions(r)?
    } else {
        return None;
    };
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

/// Walk the segments to the frame header; embedded thumbnails and profiles are skipped, not read.
fn jpeg_dimensions<R: Read + Seek>(r: &mut R) -> Option<Dims> {
    r.seek(SeekFrom::Start(2)).ok()?;
    for _ in 0..1000 {
        let mut b = [0u8; 1];
        r.read_exact(&mut b).ok()?;
        if b[0] != 0xff {
            return None;
        }
        while b[0] == 0xff {
            r.read_exact(&mut b).ok()?;
        }
        let marker = b[0];
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        // End of image or start of the picture data without a frame header.
        if matches!(marker, 0xd9 | 0xda) {
            return None;
        }
        let mut len = [0u8; 2];
        r.read_exact(&mut len).ok()?;
        let len = i64::from(u16::from_be_bytes(len));
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let mut f = [0u8; 5];
            r.read_exact(&mut f).ok()?;
            let be = |a: u8, b: u8| u32::from(u16::from_be_bytes([a, b]));
            return Some((be(f[3], f[4]), be(f[1], f[2])));
        }
        r.seek(SeekFrom::Current((len - 2).max(0))).ok()?;
    }
    None
}

// ---------------------------------------------------------------------------
// Facts fetched beside the window thread
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Free(PathBuf),
    Dims(PathBuf, i64, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fact {
    Free(Option<u64>),
    Dims(Option<Dims>),
}

/// How old a free-space reading may get before the next repaint asks again.
const FREE_TTL: Duration = Duration::from_secs(2);
/// A local disk answers within this; waiting saves a second repaint.
const GRACE: Duration = Duration::from_millis(3);
/// Unanswered questions (a dead share) stop speeding up the event loop after this.
const PATIENCE: Duration = Duration::from_secs(2);
const MAX_PENDING: usize = 8;

pub struct StatusProbe {
    known: HashMap<Key, (Fact, Instant)>,
    pending: HashMap<Key, Instant>,
    tx: mpsc::Sender<(Key, Fact)>,
    rx: mpsc::Receiver<(Key, Fact)>,
}

impl StatusProbe {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { known: HashMap::new(), pending: HashMap::new(), tx, rx }
    }

    /// Free bytes of the drive that holds `dir`.
    pub fn free_space(&mut self, dir: &Path) -> Option<u64> {
        match self.ask(Key::Free(dir.to_path_buf())) {
            Some(Fact::Free(f)) => f,
            _ => None,
        }
    }

    /// `None` while unknown, `Some(None)` when the file has no readable dimensions.
    pub fn dimensions(&mut self, e: &DirEntryItem) -> Option<Option<Dims>> {
        if !e.is_image || e.is_dir || e.archive_member.is_some() {
            return Some(None);
        }
        match self.ask(Key::Dims(e.path.clone(), e.mtime, e.size)) {
            Some(Fact::Dims(d)) => Some(d),
            _ => None,
        }
    }

    fn ask(&mut self, key: Key) -> Option<Fact> {
        let known = self.known.get(&key).copied();
        let fresh = known.is_some_and(|(f, at)| matches!(f, Fact::Dims(_)) || at.elapsed() < FREE_TTL);
        if !fresh && !self.pending.contains_key(&key) && self.pending.len() < MAX_PENDING {
            self.pending.insert(key.clone(), Instant::now());
            let (tx, job) = (self.tx.clone(), key.clone());
            let started = thread::Builder::new().name("nfua-status-info".into()).spawn(move || {
                let fact = match &job {
                    Key::Free(p) => Fact::Free(fs_ops::statvfs_path(p).map(|(_, free)| free)),
                    Key::Dims(p, ..) => Fact::Dims(image_dimensions(p)),
                };
                let _ = tx.send((job, fact));
            });
            if started.is_err() {
                self.pending.remove(&key);
            } else if known.is_none() {
                let until = Instant::now() + GRACE;
                while self.pending.contains_key(&key) {
                    let Ok(got) = self.rx.recv_timeout(until.saturating_duration_since(Instant::now())) else {
                        break;
                    };
                    self.store(got);
                }
            }
        }
        self.known.get(&key).map(|(f, _)| *f)
    }

    /// `true` when the bar would read differently.
    fn store(&mut self, (key, fact): (Key, Fact)) -> bool {
        self.pending.remove(&key);
        if self.known.len() >= 256 {
            self.known.clear();
        }
        self.known.insert(key, (fact, Instant::now())).is_none_or(|(old, _)| old != fact)
    }

    /// Take finished answers; `true` asks for a repaint.
    pub fn poll(&mut self) -> bool {
        let mut news = false;
        while let Ok(got) = self.rx.try_recv() {
            news |= self.store(got);
        }
        news
    }

    /// An answer is due any moment.
    pub fn is_waiting(&self) -> bool {
        self.pending.values().any(|t| t.elapsed() < PATIENCE)
    }
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// Format an item count for an explicit BCP-47 `lang` tag via [`i18n::format_items_count`],
/// preserving English singular `"1 item"` and comma-grouped integers for `"en"`.
pub fn format_count_for(lang: &str, n: usize) -> String {
    let resolved = i18n::resolve_locale(lang).code;
    if resolved == "en" {
        if n == 1 {
            return "1 item".to_string();
        }
        return i18n::t_for("en", MsgKey::ItemsCount)
            .replace("{count}", &fs_ops::fmt_num_commas(n as u64));
    }
    i18n::format_items_count(resolved, n)
}

/// The parts of the status bar, in order, for an explicit `lang` tag. `dims` as from
/// [`StatusProbe::dimensions`]. `folder_file_bytes` is the total size of direct files in
/// the current view when nothing is selected.
pub fn segments_for(
    lang: &str,
    total: usize,
    folder_file_bytes: Option<u64>,
    selected: &[&DirEntryItem],
    free: Option<u64>,
    dims: Option<Option<Dims>>,
) -> Vec<String> {
    let resolved = i18n::resolve_locale(lang).code;
    let count = |n: usize| format_count_for(lang, n);
    let mut out = vec![count(total)];
    if selected.is_empty() {
        if let Some(bytes) = folder_file_bytes {
            out.push(fs_ops::fmt_size(bytes));
        }
        out.extend(free.map(|b| {
            let sz = fs_ops::fmt_size(b);
            if resolved == "en" {
                format!("{sz} free")
            } else {
                format!("{} {sz}", i18n::tr_locale(resolved, "Free space:"))
            }
        }));
        return out;
    }
    let mut sel = if resolved == "en" {
        format!("{} selected", count(selected.len()))
    } else {
        format!("{} {}", i18n::tr_locale(resolved, "Items:"), count(selected.len()))
    };
    if selected.iter().any(|e| !e.is_dir) {
        let bytes = selected.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
        sel.push_str(&format!("  {}", fs_ops::fmt_size(bytes)));
    }
    out.push(sel);
    if let [e] = selected {
        let when = fs_ops::fmt_mtime(e.mtime);
        if e.is_dir {
            if !when.is_empty() {
                if resolved == "en" {
                    out.push(format!("Modified: {when}"));
                } else {
                    out.push(format!("{} {when}", i18n::tr_locale(resolved, "Modified:")));
                }
            }
            return out;
        }
        match dims {
            Some(Some((w, h))) => out.push(format!("{w} × {h}")),
            Some(None) if !e.kind_label.is_empty() => {
                out.push(i18n::tr_dyn_locale(resolved, &e.kind_label).into_owned());
            }
            _ => {}
        }
        if !when.is_empty() {
            out.push(when);
        }
    }
    out
}

/// The parts of the status bar, in order, using the active i18n locale. `dims` as from
/// [`StatusProbe::dimensions`]. `folder_file_bytes` is the total size of direct files in
/// the current view when nothing is selected.
pub fn segments(
    total: usize,
    folder_file_bytes: Option<u64>,
    selected: &[&DirEntryItem],
    free: Option<u64>,
    dims: Option<Option<Dims>>,
) -> Vec<String> {
    segments_for(&i18n::active_locale(), total, folder_file_bytes, selected, free, dims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn dims(bytes: &[u8]) -> Option<Dims> {
        header_dimensions(&mut Cursor::new(bytes))
    }

    /// Real files written by the encoders the app ships with.
    #[test]
    fn encoded_pictures_report_their_size() {
        use image::ImageFormat as F;
        let img = image::RgbImage::from_pixel(321, 123, image::Rgb([9, 80, 200]));
        for f in [F::Png, F::Jpeg, F::WebP, F::Gif, F::Bmp] {
            let mut out = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(img.clone()).write_to(&mut out, f).unwrap();
            let bytes = out.into_inner();
            assert_eq!(dims(&bytes), Some((321, 123)), "{f:?}");
            assert_eq!(dims(&bytes[..9.min(bytes.len())]), None, "cut {f:?}");
        }
    }

    #[test]
    fn hand_made_headers() {
        // Lossy WebP.
        let mut v = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a".to_vec();
        v.extend([0x80, 0x07 | 0x40, 0x38, 0x04]); // scaling bits are not part of the size
        assert_eq!(dims(&v), Some((1920, 1080)));
        // Extended WebP: 24-bit sizes minus one.
        let mut v = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        v.extend([0xff, 0x0e, 0x00, 0x6f, 0x08, 0x00]);
        assert_eq!(dims(&v), Some((3840, 2160)));
        // BMP stored from the top, and the old 12-byte header.
        let mut v = b"BM".to_vec();
        v.extend([0; 12]);
        v.extend(40u32.to_le_bytes());
        v.extend(640i32.to_le_bytes());
        v.extend((-480i32).to_le_bytes());
        assert_eq!(dims(&v), Some((640, 480)));
        let mut v = b"BM".to_vec();
        v.extend([0; 12]);
        v.extend(12u32.to_le_bytes());
        v.extend([64, 0, 32, 0]);
        assert_eq!(dims(&v), Some((64, 32)));
        // Broken or foreign files.
        for bad in [&b""[..], b"BM", b"GIF89a", b"\xff\xd8", b"\xff\xd8\xff\xda\0\x02", b"plain text, no picture at all....."] {
            assert_eq!(dims(bad), None, "{bad:?}");
        }
    }

    /// The frame header can come after a large profile: it must be skipped, not read.
    #[test]
    fn jpeg_is_skipped_through_not_read() {
        struct Counting<R>(R, usize);
        impl<R: Read> Read for Counting<R> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(b)?;
                self.1 += n;
                Ok(n)
            }
        }
        impl<R: Seek> Seek for Counting<R> {
            fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(p)
            }
        }
        let mut v = vec![0xff, 0xd8];
        for _ in 0..20 {
            v.extend([0xff, 0xe2, 0xff, 0xff]);
            v.extend(vec![0xc0; 65533]);
        }
        v.extend([0xff, 0xff, 0xc2, 0, 17, 8]); // a fill byte, then a progressive frame header
        v.extend(4000u16.to_be_bytes());
        v.extend(6000u16.to_be_bytes());
        let mut r = Counting(Cursor::new(v), 0);
        assert_eq!(header_dimensions(&mut r), Some((6000, 4000)));
        assert!(r.1 < 1024, "{} bytes read", r.1);
    }

    fn entry(name: &str, is_dir: bool, size: u64) -> DirEntryItem {
        DirEntryItem {
            name: name.into(),
            name_lower: name.to_lowercase(),
            path: PathBuf::from("/nonexistent").join(name),
            is_dir,
            is_symlink: false,
            is_appimage: false,
            is_archive: false,
            is_video: false,
            is_image: name.ends_with(".png"),
            size,
            mtime: 1_796_290_000,
            kind_label: if is_dir { "File folder" } else { "TXT File" }.into(),
            icon_name: String::new(),
            trash_orig: None,
            trash_info: None,
            archive_member: None,
        }
    }

    #[test]
    fn status_text() {
        let _i18n_guard = crate::test_locale_guard("en");
        const MB: u64 = 1024 * 1024;
        let (pic, txt, dir) = (entry("a.png", false, 5 * MB), entry("b.txt", false, 3 * MB), entry("d", true, 4096));
        let mut vid = entry("clip.mp4", false, 842 * MB);
        vid.is_video = true;
        vid.kind_label = "MP4 Video".into();
        let size = fs_ops::fmt_size;
        let when = fs_ops::fmt_mtime(pic.mtime);
        let free = Some(896 * 1024 * MB);
        // Nothing selected: optional total size of folder files + free space, or just count where there is no drive.
        assert_eq!(segments(251, None, &[], free, None), ["251 items", "896 GB free"]);
        assert_eq!(
            segments(13, Some(2_587_717_795), &[], Some(742 * 1024 * MB), None),
            ["13 items", &size(2_587_717_795), "742 GB free"]
        );
        assert_eq!(segments(1, None, &[], None, None), ["1 item"]);
        // One file (image, text, video).
        let one = format!("1 item selected  {}", size(5 * MB));
        assert_eq!(segments(251, Some(8 * MB), &[&pic], free, Some(Some((3840, 2160)))), ["251 items", &one, "3840 × 2160", &when]);
        assert_eq!(segments(251, Some(8 * MB), &[&pic], free, None), ["251 items", &one, &when], "size still unknown");
        let one = format!("1 item selected  {}", size(3 * MB));
        assert_eq!(segments(251, Some(8 * MB), &[&txt], free, Some(None)), ["251 items", &one, "TXT File", &when]);
        let one_vid = format!("1 item selected  {}", size(842 * MB));
        assert_eq!(
            segments(13, Some(850 * MB), &[&vid], free, Some(None)),
            ["13 items", &one_vid, "MP4 Video", &when]
        );
        // One folder: no size, nothing is walked.
        let m = format!("Modified: {when}");
        assert_eq!(segments(251, None, &[&dir], free, Some(None)), ["251 items", "1 item selected", &m]);
        // Several: the files' sizes only.
        let sum = format!("3 items selected  {}", size(8 * MB));
        assert_eq!(segments(251, Some(8 * MB), &[&pic, &txt, &dir], free, Some(None)), ["251 items", &sum]);
        assert_eq!(segments(251, None, &[&dir, &dir], free, Some(None)), ["251 items", "2 items selected"]);
        // Unknown date.
        let undated = DirEntryItem { mtime: 0, ..dir.clone() };
        assert_eq!(segments(2, None, &[&undated], None, None), ["2 items", "1 item selected"]);
    }

    #[test]
    fn status_text_localizes_items_count_uk_and_de() {
        assert_eq!(segments_for("uk", 251, None, &[], None, None), [i18n::format_items_count("uk", 251)]);
        assert_eq!(segments_for("uk", 251, None, &[], None, None)[0], "251 елементів");
        assert_eq!(segments_for("de", 251, None, &[], None, None), [i18n::format_items_count("de", 251)]);
        assert_eq!(segments_for("de", 251, None, &[], None, None)[0], "251 Elemente");

        let _uk_guard = crate::test_locale_guard("uk");
        assert_eq!(segments(17, None, &[], None, None), ["17 елементів"]);
    }

    #[test]
    fn probe_answers_beside_the_window_thread() {
        let dir = std::env::temp_dir().join(format!("nfua-status-info-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("p.png");
        image::RgbImage::new(40, 30).save(&file).unwrap();
        let mut probe = StatusProbe::new();
        let mut wait = |ask: &mut dyn FnMut(&mut StatusProbe) -> bool| {
            let t = Instant::now();
            while !ask(&mut probe) {
                assert!(t.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(1));
                probe.poll();
            }
        };
        wait(&mut |p| p.free_space(&dir).is_some());
        let pic = DirEntryItem { path: file, ..entry("p.png", false, 1) };
        wait(&mut |p| p.dimensions(&pic) == Some(Some((40, 30))));
        let gone = entry("gone.png", false, 1);
        wait(&mut |p| p.dimensions(&gone) == Some(None));
        assert_eq!(probe.dimensions(&entry("b.txt", false, 1)), Some(None), "not asked at all");
        assert!(!probe.is_waiting());
        fs::remove_dir_all(&dir).unwrap();
    }
}
