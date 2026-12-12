//! Direct FreeType arbitrary-font-file renderer for Font Tiles & Font Viewer waterfall.
//!
//! Renders any `.ttf`/`.otf`/`.ttc`/`.otc`/`.woff`/`.woff2` at its exact face index with
//! shell-wide smoothing parity (`TextMode::HardPixel` vs `TextMode::Smooth`), using a bounded
//! LRU cache of open `FT_Face` handles so RAM stays minimal even with 300+ installed fonts.

use nfua_common_rs::text::TextMode;
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;

// Verified FreeType x86_64 Linux ABI offsets & constants (same as nfua-common-rs/src/text.rs)
const FT_FACE_GLYPH_OFFSET: usize = 152;
const FT_FACE_SIZE_OFFSET: usize = 160;
const FT_SIZE_METRICS_OFFSET: usize = 24;
const FT_METRICS_ASCENDER_OFFSET: usize = 24;
const FT_METRICS_DESCENDER_OFFSET: usize = 32;
const FT_METRICS_HEIGHT_OFFSET: usize = 40;
const FT_SLOT_ADVANCE_OFFSET: usize = 128;
const FT_SLOT_BITMAP_OFFSET: usize = 152;
const FT_SLOT_BITMAP_LEFT_OFFSET: usize = 192;
const FT_SLOT_BITMAP_TOP_OFFSET: usize = 196;

const FT_LOAD_DEFAULT: i32 = 0;
const FT_LOAD_MONOCHROME: i32 = 1 << 12;
const FT_LOAD_TARGET_LIGHT: i32 = 1 << 16;
const FT_LOAD_TARGET_MONO: i32 = 2 << 16;
const FT_RENDER_MODE_NORMAL: u32 = 0;
const FT_RENDER_MODE_MONO: u32 = 2;
const FT_PIXEL_MODE_MONO: u8 = 1;
const FT_PIXEL_MODE_GRAY: u8 = 2;

const MAX_OPEN_FACES: usize = 48;

pub const LATIN_SAMPLE: &str = "Abg";

#[repr(C)]
#[derive(Copy, Clone)]
struct FtBitmapRaw {
    rows: u32,
    width: u32,
    pitch: i32,
    buffer: *const u8,
    num_grays: u16,
    pixel_mode: u8,
    palette_mode: u8,
    palette: *mut libc::c_void,
}

struct FtLib {
    handle: *mut libc::c_void,
    library: *mut libc::c_void,
    new_face: unsafe extern "C" fn(
        *mut libc::c_void,
        *const libc::c_char,
        libc::c_long,
        *mut *mut libc::c_void,
    ) -> libc::c_int,
    done_face: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    done_ft: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    set_pixel_sizes: unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int,
    get_char_index: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32,
    load_glyph: unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> libc::c_int,
    render_glyph: unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int,
}

impl FtLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libfreetype.so.6".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            let init_ft = sym!(
                c"FT_Init_FreeType",
                unsafe extern "C" fn(*mut *mut libc::c_void) -> libc::c_int
            );
            let mut library: *mut libc::c_void = std::ptr::null_mut();
            if init_ft(&mut library) != 0 || library.is_null() {
                libc::dlclose(h);
                return None;
            }
            Some(Self {
                handle: h,
                library,
                new_face: sym!(
                    c"FT_New_Face",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        *const libc::c_char,
                        libc::c_long,
                        *mut *mut libc::c_void,
                    ) -> libc::c_int
                ),
                done_face: sym!(
                    c"FT_Done_Face",
                    unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
                ),
                done_ft: sym!(
                    c"FT_Done_FreeType",
                    unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
                ),
                set_pixel_sizes: sym!(
                    c"FT_Set_Pixel_Sizes",
                    unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int
                ),
                get_char_index: sym!(
                    c"FT_Get_Char_Index",
                    unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32
                ),
                load_glyph: sym!(
                    c"FT_Load_Glyph",
                    unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> libc::c_int
                ),
                render_glyph: sym!(
                    c"FT_Render_Glyph",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int
                ),
            })
        }
    }
}

impl Drop for FtLib {
    fn drop(&mut self) {
        unsafe {
            (self.done_ft)(self.library);
            libc::dlclose(self.handle);
        }
    }
}

struct OpenFace {
    ptr: *mut libc::c_void,
    last_px: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct FaceMetrics {
    pub ascent: i32,
    pub descent: i32,
    pub height: i32,
}

/// Bounded-LRU FreeType renderer for arbitrary font files.
pub struct FaceRenderer {
    ft: FtLib,
    faces: HashMap<(String, i32), OpenFace>,
    lru: VecDeque<(String, i32)>,
    sample_cache: HashMap<(String, i32, usize), String>,
    script_cache: HashMap<(String, i32), String>,
    mode: TextMode,
}

impl FaceRenderer {
    pub fn new(mode: TextMode) -> Option<Self> {
        let ft = FtLib::open()?;
        Some(Self {
            ft,
            faces: HashMap::new(),
            lru: VecDeque::new(),
            sample_cache: HashMap::new(),
            script_cache: HashMap::new(),
            mode,
        })
    }

    pub fn set_mode(&mut self, mode: TextMode) {
        self.mode = mode;
    }

    pub fn mode(&self) -> TextMode {
        self.mode
    }

    pub fn clear_caches(&mut self) {
        self.sample_cache.clear();
        self.script_cache.clear();
    }

    fn get_face(&mut self, file: &str, index: i32) -> Option<*mut libc::c_void> {
        let key = (file.to_string(), index);
        if let Some(f) = self.faces.get(&key) {
            return Some(f.ptr);
        }
        let c_path = CString::new(file.as_bytes()).ok()?;
        let mut ptr: *mut libc::c_void = std::ptr::null_mut();
        let rc = unsafe {
            (self.ft.new_face)(
                self.ft.library,
                c_path.as_ptr(),
                libc::c_long::from(index.max(0)),
                &mut ptr,
            )
        };
        if rc != 0 || ptr.is_null() {
            return None;
        }
        if self.faces.len() >= MAX_OPEN_FACES {
            if let Some(evict) = self.lru.pop_front() {
                if let Some(old) = self.faces.remove(&evict) {
                    unsafe {
                        let _ = (self.ft.done_face)(old.ptr);
                    }
                }
            }
        }
        self.lru.push_back(key.clone());
        self.faces.insert(key, OpenFace { ptr, last_px: 0 });
        Some(ptr)
    }

    fn ensure_size(&mut self, file: &str, index: i32, phys_px: u32) -> Option<*mut libc::c_void> {
        let px = phys_px.max(1);
        let ptr = self.get_face(file, index)?;
        let key = (file.to_string(), index);
        if let Some(entry) = self.faces.get_mut(&key) {
            if entry.last_px != px {
                unsafe {
                    let _ = (self.ft.set_pixel_sizes)(entry.ptr, 0, px);
                }
                entry.last_px = px;
            }
        }
        Some(ptr)
    }

    pub fn metrics(&mut self, file: &str, index: i32, phys_px: u32) -> FaceMetrics {
        let px = phys_px.max(1);
        let fallback = FaceMetrics {
            ascent: ((px as f32) * 0.8).round() as i32,
            descent: ((px as f32) * 0.2).round() as i32,
            height: px as i32,
        };
        let Some(ptr) = self.ensure_size(file, index, px) else {
            return fallback;
        };
        unsafe {
            let size_ptr = *(ptr.cast::<u8>().add(FT_FACE_SIZE_OFFSET).cast::<*const u8>());
            if size_ptr.is_null() {
                return fallback;
            }
            let mp = size_ptr.add(FT_SIZE_METRICS_OFFSET);
            let asc_26 = *(mp.add(FT_METRICS_ASCENDER_OFFSET).cast::<libc::c_long>());
            let desc_26 = *(mp.add(FT_METRICS_DESCENDER_OFFSET).cast::<libc::c_long>());
            let h_26 = *(mp.add(FT_METRICS_HEIGHT_OFFSET).cast::<libc::c_long>());
            let ascent = ((asc_26 + 32) >> 6) as i32;
            let descent = ((-desc_26 + 32) >> 6) as i32;
            let height = ((h_26 + 32) >> 6).max(px as libc::c_long) as i32;
            FaceMetrics {
                ascent,
                descent,
                height,
            }
        }
    }

    fn supports_char(&self, ptr: *mut libc::c_void, ch: char) -> bool {
        unsafe { (self.ft.get_char_index)(ptr, ch as libc::c_ulong) != 0 }
    }

    /// Representative sample for a font tile (`n = 3`) or non-Latin viewer alphabet (`n = 40`).
    pub fn sample_for(&mut self, file: &str, index: i32, n: usize) -> String {
        let ck = (file.to_string(), index, n);
        if let Some(hit) = self.sample_cache.get(&ck) {
            return hit.clone();
        }
        let Some(ptr) = self.get_face(file, index) else {
            return LATIN_SAMPLE.chars().take(n).collect();
        };

        let mut text: Option<String> = None;
        if LATIN_SAMPLE.chars().all(|c| self.supports_char(ptr, c)) && n == 3 {
            text = Some(LATIN_SAMPLE.to_string());
        }

        if text.is_none() {
            const SCRIPT_SAMPLES: &[&str] = &[
                // Thai
                "ขฅยงจฉชซฌญฎฏฐฑฒณดตถทธนบปผฝพฟภมยรลวศษสหฬอฮ",
                // Arabic
                "أبجدهوزحطيكلمنسعفصقرشتثخذضظغ",
                // Hebrew
                "אבגדהוזחטיכלמנסעפצקרשת",
                // Armenian
                "ԱԲԳԴԵԶԷԸԹԺԻԼԽԾԿՀՁՂՃՄՅՆՇՈՉՊՋՌՍՎՏՐՑՒՓՔ",
                // Georgian
                "აბგდევზთიკლმნოპჟრსტუფქღყშჩცძწჭხჯჰ",
                // Devanagari
                "अआइईउऊएऐओऔकखगघचछजझटठडढणतथदधनपफबभमयरलवशषसह",
                // Bengali
                "অআইঈউঊএঐওঔকখগঘচছজঝটঠডঢণতথদধনপফবভমযরলশষসহ",
                // Greek
                "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡΣΤΥΦΧΨΩαβγδεζηθικλμνξοπρστυφχψω",
                // Cyrillic (Ukrainian alphabet)
                "АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯабвгґдеєжзиіїйклмнопрстуфхцчшщьюя",
                // CJK
                "中文范例字体测试天地玄黄宇宙洪荒日月盈昃辰宿列张",
                // Hiragana / Katakana
                "あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほ",
                // Hangul
                "가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허",
                // Lao
                "ກຂຄງຈສຊຍດຕຖທນບປຜຝພຟມຢຣລວຫອຮ",
            ];
            for sample in SCRIPT_SAMPLES {
                let picked: String = sample
                    .chars()
                    .filter(|&c| self.supports_char(ptr, c))
                    .take(n)
                    .collect();
                if picked.chars().count() >= n.min(2) {
                    text = Some(picked);
                    break;
                }
            }
        }

        if text.is_none() {
            let mut found = String::new();
            const RANGES: &[(u32, u32)] = &[
                (0x0041, 0x007f),
                (0x0021, 0x0041),
                (0xf021, 0xf100),
                (0x2190, 0x2800),
                (0x1f300, 0x1f700),
                (0xe000, 0xf900),
            ];
            'outer: for &(lo, hi) in RANGES {
                for cp in lo..hi {
                    if let Some(ch) = char::from_u32(cp) {
                        if self.supports_char(ptr, ch) {
                            found.push(ch);
                            if found.chars().count() >= n {
                                break 'outer;
                            }
                        }
                    }
                }
            }
            if !found.is_empty() {
                text = Some(found);
            }
        }

        let res = text.unwrap_or_else(|| LATIN_SAMPLE.chars().take(n).collect());
        self.sample_cache.insert(ck, res.clone());
        res
    }

    /// Writing systems supported by this face (for "Designed for" column & details pane).
    pub fn designed_for(&mut self, file: &str, index: i32) -> String {
        let ck = (file.to_string(), index);
        if let Some(hit) = self.script_cache.get(&ck) {
            return hit.clone();
        }
        let Some(ptr) = self.get_face(file, index) else {
            return String::new();
        };
        const CHECKS: &[(&str, &[char])] = &[
            ("Latin", &['A', 'b', 'g']),
            ("Greek", &['Α', 'β', 'Ω']),
            ("Cyrillic", &['А', 'б', 'Я']),
            ("Armenian", &['Ա', 'բ']),
            ("Hebrew", &['א', 'ב']),
            ("Arabic", &['ا', 'ب']),
            ("Devanagari", &['अ', 'क']),
            ("Bengali", &['অ', 'ক']),
            ("Thai", &['ก', 'ข']),
            ("Lao", &['ກ', 'ຂ']),
            ("Georgian", &['ა', 'ბ']),
            ("Vietnamese", &['ă', 'đ', 'ơ']),
            ("Japanese", &['あ', 'ア']),
            ("Korean", &['가', '나']),
            ("Simplified Chinese", &['中', '文']),
        ];
        let mut names = Vec::new();
        for &(label, chars) in CHECKS {
            if chars.iter().all(|&c| self.supports_char(ptr, c)) {
                names.push(label);
            }
        }
        if names.is_empty()
            && (self.supports_char(ptr, '\u{2190}')
                || self.supports_char(ptr, '\u{f021}')
                || self.supports_char(ptr, '\u{e000}'))
        {
            names.push("Symbol");
        }
        let joined = names.join("; ");
        self.script_cache.insert(ck, joined.clone());
        joined
    }

    pub fn supports_all(&mut self, file: &str, index: i32, text: &str) -> bool {
        let Some(ptr) = self.get_face(file, index) else {
            return false;
        };
        text.chars()
            .filter(|c| !c.is_whitespace())
            .all(|c| self.supports_char(ptr, c))
    }

    /// Measure physical pixel width of `text` rendered with this font face at `phys_px`.
    pub fn measure_width(&mut self, file: &str, index: i32, text: &str, phys_px: u32) -> i32 {
        let Some(ptr) = self.ensure_size(file, index, phys_px) else {
            return 0;
        };
        let load_flags = match self.mode {
            TextMode::HardPixel => FT_LOAD_DEFAULT | FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME,
            TextMode::Smooth => FT_LOAD_DEFAULT | FT_LOAD_TARGET_LIGHT,
        };
        let mut pen_x = 0i32;
        let mut max_right = 0i32;
        for ch in text.chars() {
            unsafe {
                let gid = (self.ft.get_char_index)(ptr, ch as libc::c_ulong);
                if (self.ft.load_glyph)(ptr, gid, load_flags) != 0 {
                    pen_x += (phys_px / 2) as i32;
                    continue;
                }
                let slot_ptr = *(ptr.cast::<u8>().add(FT_FACE_GLYPH_OFFSET).cast::<*mut u8>());
                let adv_x = *(slot_ptr.add(FT_SLOT_ADVANCE_OFFSET).cast::<libc::c_long>());
                let adv = ((adv_x + 32) >> 6) as i32;
                pen_x += adv;
                max_right = max_right.max(pen_x);
            }
        }
        max_right.max(pen_x).max(0)
    }

    /// Render `text` using `file` at `face_index` and `phys_px` onto a BGRA32 buffer.
    /// `opacity` is `0..=255` (use 255 for normal, ~115 for 45% hidden font tiles).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_line_bgra(
        &mut self,
        buf: &mut [u8],
        buf_w: u32,
        buf_h: u32,
        file: &str,
        index: i32,
        origin_x: i32,
        baseline_y: i32,
        clip_min_x: i32,
        clip_max_x: i32,
        clip_min_y: i32,
        clip_max_y: i32,
        text: &str,
        phys_px: u32,
        color_rgb: (u8, u8, u8),
        opacity: u8,
    ) -> i32 {
        if opacity == 0 || text.is_empty() {
            return 0;
        }
        let Some(ptr) = self.ensure_size(file, index, phys_px) else {
            return 0;
        };
        let (load_flags, render_mode) = match self.mode {
            TextMode::HardPixel => (
                FT_LOAD_DEFAULT | FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME,
                FT_RENDER_MODE_MONO,
            ),
            TextMode::Smooth => (FT_LOAD_DEFAULT | FT_LOAD_TARGET_LIGHT, FT_RENDER_MODE_NORMAL),
        };
        let (cr, cg, cb) = color_rgb;
        let min_x = clip_min_x.max(0);
        let max_x = clip_max_x.min(buf_w as i32);
        let min_y = clip_min_y.max(0);
        let max_y = clip_max_y.min(buf_h as i32);
        let mut pen_x = origin_x;

        for ch in text.chars() {
            if pen_x >= max_x {
                break;
            }
            unsafe {
                let gid = (self.ft.get_char_index)(ptr, ch as libc::c_ulong);
                if (self.ft.load_glyph)(ptr, gid, load_flags) != 0 {
                    pen_x += (phys_px / 2) as i32;
                    continue;
                }
                let slot_ptr = *(ptr.cast::<u8>().add(FT_FACE_GLYPH_OFFSET).cast::<*mut u8>());
                let _ = (self.ft.render_glyph)(slot_ptr.cast(), render_mode);
                let adv_x = *(slot_ptr.add(FT_SLOT_ADVANCE_OFFSET).cast::<libc::c_long>());
                let adv = ((adv_x + 32) >> 6) as i32;
                let left = *(slot_ptr.add(FT_SLOT_BITMAP_LEFT_OFFSET).cast::<libc::c_int>());
                let top = *(slot_ptr.add(FT_SLOT_BITMAP_TOP_OFFSET).cast::<libc::c_int>());
                let bm = *(slot_ptr.add(FT_SLOT_BITMAP_OFFSET).cast::<FtBitmapRaw>());
                let w = bm.width;
                let h = bm.rows;
                if w > 0 && h > 0 && !bm.buffer.is_null() {
                    let gx0 = pen_x + left;
                    let gy0 = baseline_y - top;
                    let pitch = bm.pitch;
                    for row in 0..h as i32 {
                        let dy = gy0 + row;
                        if dy < min_y || dy >= max_y {
                            continue;
                        }
                        let row_ptr = if pitch >= 0 {
                            bm.buffer.add((row as usize) * (pitch as usize))
                        } else {
                            bm.buffer.add(((h as usize - 1) - row as usize) * ((-pitch) as usize))
                        };
                        let dst_row = (dy as usize) * (buf_w as usize);
                        for col in 0..w as i32 {
                            let dx = gx0 + col;
                            if dx < min_x || dx >= max_x {
                                continue;
                            }
                            let raw_a: u8 = match bm.pixel_mode {
                                FT_PIXEL_MODE_MONO => {
                                    let byte = *row_ptr.add((col as usize) >> 3);
                                    let bit = (byte >> (7 - ((col as usize) & 7))) & 1;
                                    if bit != 0 { 255 } else { 0 }
                                }
                                FT_PIXEL_MODE_GRAY => {
                                    let s = *row_ptr.add(col as usize);
                                    if self.mode == TextMode::HardPixel {
                                        if s >= 128 { 255 } else { 0 }
                                    } else {
                                        s
                                    }
                                }
                                _ => 0,
                            };
                            if raw_a == 0 {
                                continue;
                            }
                            let a = if opacity == 255 {
                                raw_a
                            } else {
                                ((raw_a as u32 * opacity as u32 + 127) / 255) as u8
                            };
                            if a == 0 {
                                continue;
                            }
                            let off = (dst_row + dx as usize) * 4;
                            if a == 255 {
                                buf[off] = cb;
                                buf[off + 1] = cg;
                                buf[off + 2] = cr;
                                buf[off + 3] = 255;
                            } else {
                                let au = a as u32;
                                let inv = 255u32 - au;
                                buf[off] = ((cb as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
                                buf[off + 1] =
                                    ((cg as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                                buf[off + 2] =
                                    ((cr as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                                buf[off + 3] = 255;
                            }
                        }
                    }
                }
                pen_x += adv;
            }
        }
        pen_x - origin_x
    }
}

impl Drop for FaceRenderer {
    fn drop(&mut self) {
        for (_, f) in self.faces.drain() {
            unsafe {
                let _ = (self.ft.done_face)(f.ptr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fontdb;

    #[test]
    fn test_face_renderer_samples_and_rasterizes() {
        let mut r = FaceRenderer::new(TextMode::HardPixel).expect("libfreetype available");
        let faces = fontdb::installed_faces();
        let latin = faces
            .iter()
            .find(|f| f.file.ends_with(".ttf") && f.family.to_lowercase().contains("sans"))
            .or_else(|| faces.iter().find(|f| f.file.ends_with(".ttf")));
        if let Some(f) = latin {
            let s = r.sample_for(&f.file, f.index, 3);
            assert!(!s.is_empty());
            let w = r.measure_width(&f.file, f.index, &s, 48);
            assert!(w > 10);
            let mut buf = vec![255u8; 200 * 100 * 4];
            let adv = r.draw_line_bgra(
                &mut buf,
                200,
                100,
                &f.file,
                f.index,
                10,
                60,
                0,
                200,
                0,
                100,
                &s,
                48,
                (0, 0, 0),
                255,
            );
            assert!(adv > 10);
            let dark_px = buf
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
                .count();
            assert!(dark_px > 20, "expected rasterized ink pixels, got {dark_px}");
            // HardPixel mode on white background with black ink: every pixel must be strictly 0 or 255
            for px in buf.as_chunks::<4>().0 {
                assert!(
                    (px[0] == 0 && px[1] == 0 && px[2] == 0)
                        || (px[0] == 255 && px[1] == 255 && px[2] == 255),
                    "HardPixel mode emitted grey pixel {:?}",
                    px
                );
            }
        }
    }
}
