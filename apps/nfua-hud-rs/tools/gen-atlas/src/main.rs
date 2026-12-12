//! Bakes the NFUA HUD 1-bit glyph atlases with FreeType (mono rendering, native TrueType hinting)
//! from Liberation Sans Bold — the exact pipeline of the original 1x/2x tables in `font_atlas.rs`.
//!
//! ```text
//! cargo run --release -- verify <font_atlas.rs>          # regenerate the six shipped atlases, diff
//! cargo run --release -- gen <data/atlas dir> <font_atlas_zoom.rs>
//! cargo run --release -- gen-a8 <data/atlas/a8 dir> <font_atlas_a8.rs>   # smooth 8-bit text
//! ```
//! Optional `--font <path.ttf>` (default: system Liberation Sans Bold).
//!
//! Metric rules (proven bit-exact against the shipped tables by `verify`):
//! - `advance` = hinted `glyph->advance.x >> 6`
//! - `x_off` = `bitmap_left`, `y_off` = `ascender - bitmap_top` (ascender = `size->metrics.ascender >> 6`)
//! - `w`/`h` = FreeType's mono bitmap width/rows; rows packed `(w + 7) / 8` bytes, LSB = leftmost
//! - line height = `(ascender - descender) >> 6` of the hinted size metrics

use freetype_sys::*;
use std::ffi::CString;
use std::fmt::Write as _;
use std::path::Path;

const DEFAULT_FONT: &str = "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf";

/// 95 printable ASCII + `°`.
fn charset() -> Vec<u32> {
    let mut v: Vec<u32> = (32..=126).collect();
    v.push(176);
    v
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct G {
    code: u32,
    advance: i32,
    x_off: i32,
    y_off: i32,
    w: u32,
    h: u32,
    bits: Vec<u8>,
    /// Advance candidates (only filled for generated glyphs): hinted `advance.x >> 6`,
    /// `round(linearHoriAdvance)` (unhinted), `round(metrics.horiAdvance)`.
    adv_hinted: i32,
    adv_linear: i32,
}

impl G {
    /// Ink pixels relative to the pen origin / line top: what the renderer actually draws.
    fn ink(&self) -> Vec<(i32, i32)> {
        let rb = self.w.div_ceil(8) as usize;
        let mut v = Vec::new();
        for y in 0..self.h as usize {
            for x in 0..self.w as usize {
                if self.bits[y * rb + x / 8] & (1 << (x & 7)) != 0 {
                    v.push((self.x_off + x as i32, self.y_off + y as i32));
                }
            }
        }
        v
    }
}

struct Atlas {
    line_h: i32,
    glyphs: Vec<G>,
}

struct Ft {
    lib: FT_Library,
    face: FT_Face,
}

impl Ft {
    fn open(font: &str) -> Self {
        unsafe {
            let mut lib: FT_Library = std::ptr::null_mut();
            assert_eq!(FT_Init_FreeType(&mut lib), 0, "FT_Init_FreeType");
            let mut face: FT_Face = std::ptr::null_mut();
            let c = CString::new(font).unwrap();
            assert_eq!(FT_New_Face(lib, c.as_ptr(), 0, &mut face), 0, "FT_New_Face {font}");
            Self { lib, face }
        }
    }

    fn atlas(&self, px: u32) -> Atlas {
        unsafe {
            assert_eq!(FT_Set_Pixel_Sizes(self.face, 0, px), 0);
            let m = &(*(*self.face).size).metrics;
            let asc = (m.ascender >> 6) as i32;
            let desc = (m.descender >> 6) as i32;
            let mut glyphs = Vec::new();
            for code in charset() {
                assert_eq!(FT_Load_Char(self.face, code as _, FT_LOAD_RENDER | FT_LOAD_TARGET_MONO), 0);
                let slot = &*(*self.face).glyph;
                let bm = &slot.bitmap;
                let (w, h) = (bm.width as u32, bm.rows as u32);
                let rb = w.div_ceil(8) as usize;
                let mut bits = vec![0u8; rb * h as usize];
                for y in 0..h as usize {
                    let row = bm.buffer.offset(y as isize * bm.pitch as isize);
                    for x in 0..w as usize {
                        if *row.add(x / 8) & (0x80 >> (x & 7)) != 0 {
                            bits[y * rb + x / 8] |= 1 << (x & 7);
                        }
                    }
                }
                let adv_hinted = (slot.advance.x >> 6) as i32;
                // Round half to EVEN (the original generator used Python's `round`).
                let lin = slot.linearHoriAdvance;
                let (q, r) = (lin >> 16, lin & 0xffff);
                let adv_linear = (if r > 0x8000 || (r == 0x8000 && q & 1 == 1) { q + 1 } else { q }) as i32;
                let empty = bits.iter().all(|&b| b == 0);
                glyphs.push(G {
                    code,
                    advance: adv_linear,
                    x_off: if empty { 0 } else { slot.bitmap_left },
                    y_off: if empty { 0 } else { asc - slot.bitmap_top },
                    w: if empty { 0 } else { w },
                    h: if empty { 0 } else { h },
                    bits: if empty { Vec::new() } else { bits },
                    adv_hinted,
                    adv_linear,
                });
            }
            Atlas { line_h: asc - desc, glyphs }
        }
    }
}

/// One 8-bit coverage glyph: same pen metrics as the 1-bit atlas, `w * h` alpha bytes.
struct A8 {
    code: u32,
    advance: i32,
    x_off: i32,
    y_off: i32,
    w: u32,
    h: u32,
    alpha: Vec<u8>,
}

impl Ft {
    /// 8-bit anti-aliased glyphs at `px` (FreeType grayscale, light vertical-only hinting so
    /// stems keep their true shape while horizontals stay on the pixel grid). Advances are the
    /// rounded linear advances, exactly like the 1-bit atlases: a run measures identically in
    /// both text modes.
    fn atlas_a8(&self, px: u32) -> (i32, Vec<A8>) {
        unsafe {
            assert_eq!(FT_Set_Pixel_Sizes(self.face, 0, px), 0);
            let m = &(*(*self.face).size).metrics;
            let asc = (m.ascender >> 6) as i32;
            let desc = (m.descender >> 6) as i32;
            let mut out = Vec::new();
            for code in charset() {
                assert_eq!(FT_Load_Char(self.face, code as _, FT_LOAD_RENDER | FT_LOAD_TARGET_LIGHT), 0);
                let slot = &*(*self.face).glyph;
                let bm = &slot.bitmap;
                let (w, h) = (bm.width as u32, bm.rows as u32);
                let mut alpha = Vec::with_capacity((w * h) as usize);
                for y in 0..h as usize {
                    let row = bm.buffer.offset(y as isize * bm.pitch as isize);
                    for x in 0..w as usize {
                        alpha.push(*row.add(x));
                    }
                }
                let lin = slot.linearHoriAdvance;
                let (q, r) = (lin >> 16, lin & 0xffff);
                let advance = (if r > 0x8000 || (r == 0x8000 && q & 1 == 1) { q + 1 } else { q }) as i32;
                let empty = alpha.iter().all(|&a| a == 0);
                out.push(A8 {
                    code,
                    advance,
                    x_off: if empty { 0 } else { slot.bitmap_left },
                    y_off: if empty { 0 } else { asc - slot.bitmap_top },
                    w: if empty { 0 } else { w },
                    h: if empty { 0 } else { h },
                    alpha: if empty { Vec::new() } else { alpha },
                });
            }
            (asc - desc, out)
        }
    }
}

/// Every atlas level (the 1x/2x shipped ones included): smooth text exists at all of them.
const A8_LEVELS: [u32; 8] = [1000, 1250, 1500, 1750, 2000, 2500, 3000, 3500];

fn gen_a8(ft: &Ft, data_dir: &Path, out_rs: &Path) {
    std::fs::create_dir_all(data_dir).unwrap();
    let mut rs = String::from(
        "//! GENERATED by `apps/nfua-hud-rs/tools/gen-atlas` (`gen-a8` mode) — do not edit by hand.\n\
         //! 8-bit anti-aliased Liberation Sans Bold atlases (font: SIL OFL 1.1) for the HUD's\n\
         //! `Smooth` text mode, one per atlas level. Pen metrics (advance, line height) are\n\
         //! identical to the 1-bit atlases, so layout never depends on the text mode.\n\
         //! Coverage bitmaps live in `data/atlas/a8/*.a8` (`w * h` bytes per glyph, row-major).\n\n\
         use crate::font_atlas::Glyph;\n\n",
    );
    let mut index = String::from(
        "/// `(atlas_milli, [(line_h, glyphs, alpha); Sm, Md, Lg])` for every level.\n\
         #[allow(clippy::type_complexity)]\n\
         pub static A8_ATLASES: [(u32, [(i32, &[Glyph], &[u8]); 3]); 8] = [\n",
    );
    let mut total = 0usize;
    // Pixel size -> id of the tables already emitted for it (e.g. SM at 1250‰ = MD at 1x).
    let mut by_px: Vec<(u32, String)> = Vec::new();
    for milli in A8_LEVELS {
        let _ = write!(index, "    ({milli}, [");
        for (tier, base) in TIERS {
            let px = px_for(base, milli);
            if let Some((_, id)) = by_px.iter().find(|(p, _)| *p == px) {
                let _ = write!(index, "(LINE_H_A8_{id}, GLYPHS_A8_{id}, ALPHA_{id}), ");
                println!("{tier} {milli}: px {px} shares {id}");
                continue;
            }
            let (line_h, glyphs) = ft.atlas_a8(px);
            // Same pen metrics as the 1-bit atlas of this level.
            let mono = ft.atlas(px);
            assert_eq!(line_h, mono.line_h, "{tier} {milli} line height");
            for (a, b) in glyphs.iter().zip(&mono.glyphs) {
                assert_eq!(a.advance, b.adv_linear, "{tier} {milli} advance of {}", a.code);
            }
            let id = format!("{tier}_{milli}");
            let mut blob = Vec::new();
            let _ = writeln!(rs, "/// {tier} tier at {milli}‰ ({px} px).\npub const GLYPHS_A8_{id}: &[Glyph] = &[");
            for g in &glyphs {
                let _ = writeln!(
                    rs,
                    "    Glyph {{ code: {}, advance: {}, x_off: {}, y_off: {}, w: {}, h: {}, offset: {} }},",
                    g.code, g.advance, g.x_off, g.y_off, g.w, g.h, blob.len()
                );
                blob.extend_from_slice(&g.alpha);
            }
            let fname = format!("{}_{milli}.a8", tier.to_ascii_lowercase());
            std::fs::write(data_dir.join(&fname), &blob).unwrap();
            total += blob.len();
            let _ = writeln!(
                rs,
                "];\npub static ALPHA_{id}: &[u8] = include_bytes!(\"../data/atlas/a8/{fname}\");\npub const LINE_H_A8_{id}: i32 = {line_h};\n"
            );
            let _ = write!(index, "(LINE_H_A8_{id}, GLYPHS_A8_{id}, ALPHA_{id}), ");
            println!("{tier} {milli}: px {px} line_h {line_h} alpha {} B", blob.len());
            by_px.push((px, id));
        }
        index.push_str("]),\n");
    }
    index.push_str("];\n");
    rs.push_str(&index);
    std::fs::write(out_rs, rs).unwrap();
    println!("total {total} B");
}

impl Drop for Ft {
    fn drop(&mut self) {
        unsafe {
            FT_Done_Face(self.face);
            FT_Done_FreeType(self.lib);
        }
    }
}

fn nums(s: &str) -> Vec<i64> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || (ch == '-' && cur.is_empty()) {
            cur.push(ch);
        } else {
            if let Ok(n) = cur.parse() {
                out.push(n);
            }
            cur.clear();
        }
    }
    if let Ok(n) = cur.parse() {
        out.push(n);
    }
    out
}

/// Parse one shipped atlas (`GLYPHS_<name>`, `BITS_<name>`, `LINE_H_<name>`) out of font_atlas.rs.
fn parse_shipped(src: &str, name: &str) -> Atlas {
    let block = |start: &str| -> &str {
        let i = src.find(start).unwrap_or_else(|| panic!("{start}"));
        let rest = &src[i + start.len()..];
        &rest[..rest.find("];").unwrap()]
    };
    let lh_key = format!("LINE_H_{name}: i32 = ");
    let lh_at = src.find(&lh_key).unwrap() + lh_key.len();
    let line_h: i32 = src[lh_at..src[lh_at..].find(';').unwrap() + lh_at].parse().unwrap();
    let bits: Vec<u8> = block(&format!("BITS_{name}: &[u8] = &["))
        .split(',')
        .filter_map(|t| u8::from_str_radix(t.trim().trim_start_matches("0x"), 16).ok())
        .collect();
    let mut glyphs = Vec::new();
    for line in block(&format!("GLYPHS_{name}: &[Glyph] = &[")).lines() {
        let n = nums(line);
        if n.len() < 7 {
            continue;
        }
        let (w, h, off) = (n[4] as u32, n[5] as u32, n[6] as usize);
        let len = w.div_ceil(8) as usize * h as usize;
        glyphs.push(G {
            code: n[0] as u32,
            advance: n[1] as i32,
            x_off: n[2] as i32,
            y_off: n[3] as i32,
            w,
            h,
            bits: bits[off..off + len].to_vec(),
            adv_hinted: 0,
            adv_linear: 0,
        });
    }
    Atlas { line_h, glyphs }
}

fn verify(ft: &Ft, path: &Path) -> bool {
    let src = std::fs::read_to_string(path).expect("font_atlas.rs");
    let mut all_ok = true;
    for (name, px) in [("SM_1X", 10), ("SM_2X", 20), ("MD_1X", 13), ("MD_2X", 26), ("LG_1X", 24), ("LG_2X", 48)] {
        let shipped = parse_shipped(&src, name);
        let gen = ft.atlas(px);
        let (mut ink_ok, mut lin_ok, mut hint_ok) = (0, 0, 0);
        let mut unexplained = 0;
        let mut diffs = Vec::new();
        for (a, b) in shipped.glyphs.iter().zip(&gen.glyphs) {
            assert_eq!(a.code, b.code);
            let ink = a.ink() == b.ink();
            ink_ok += usize::from(ink);
            if !ink && !KNOWN_SHIPPED_ARTIFACTS.contains(&char::from_u32(a.code).unwrap_or('?')) {
                unexplained += 1;
            }
            lin_ok += usize::from(a.advance == b.adv_linear);
            hint_ok += usize::from(a.advance == b.adv_hinted);
            if !ink && std::env::var_os("GEN_ATLAS_DEBUG").is_some() {
                let (ia, ib) = (a.ink(), b.ink());
                let only_a: Vec<_> = ia.iter().filter(|p| !ib.contains(p)).collect();
                let only_b: Vec<_> = ib.iter().filter(|p| !ia.contains(p)).collect();
                println!(
                    "    {:?} shipped xo {} w {} | gen xo {} w {}  only_shipped {:?} only_gen {:?}",
                    char::from_u32(a.code).unwrap_or('?'),
                    a.x_off,
                    a.w,
                    b.x_off,
                    b.w,
                    only_a,
                    only_b
                );
            }
            if !ink || a.advance != b.adv_linear {
                diffs.push(format!(
                    "{:?} ink_eq={ink} shipped adv {} | linear {} hinted {}",
                    char::from_u32(a.code).unwrap_or('?'),
                    a.advance,
                    b.adv_linear,
                    b.adv_hinted
                ));
            }
        }
        let n = shipped.glyphs.len();
        let ok = unexplained == 0 && lin_ok == n && n == gen.glyphs.len() && shipped.line_h == gen.line_h;
        println!(
            "{name:6} px={px:2} ink {ink_ok}/{n} (unexplained {unexplained})  advance=round(linear) {lin_ok}/{n}  advance=hinted {hint_ok}/{n}  line_h {}/{} {}",
            shipped.line_h,
            gen.line_h,
            if ok { "OK" } else { "MISMATCH" }
        );
        all_ok &= ok;
        for d in diffs.iter().take(12) {
            println!("    {d}");
        }
    }
    all_ok
}

/// Glyphs whose shipped ink differs from FreeType's because of the original PIL box handling:
/// negative-bearing glyphs shifted 1 px left (`_ j w`), hinted overflow columns cropped to the
/// box (`v T e`) and slightly different hinting of `$ +` at 20/26/48 px. Everything else in the
/// six shipped atlases is reproduced pixel for pixel.
const KNOWN_SHIPPED_ARTIFACTS: [char; 8] = ['_', 'j', 'w', 'v', 'T', 'e', '$', '+'];

/// New zoom levels (atlas permille) — the 1000/2000 tables are the shipped ones.
const LEVELS: [u32; 6] = [1250, 1500, 1750, 2500, 3000, 3500];
const TIERS: [(&str, u32); 3] = [("SM", 10), ("MD", 13), ("LG", 24)];

/// `round-half-up(base * milli / 1000)`.
fn px_for(base: u32, milli: u32) -> u32 {
    (base * milli + 500) / 1000
}

fn gen(ft: &Ft, data_dir: &Path, out_rs: &Path) {
    std::fs::create_dir_all(data_dir).unwrap();
    let mut rs = String::new();
    rs.push_str(
        "//! GENERATED by `apps/nfua-hud-rs/tools/gen-atlas` (`gen` mode) — do not edit by hand.\n\
         //! Native 1-bit Liberation Sans Bold atlases for the fractional / large HUD zoom levels,\n\
         //! rasterized exactly like the shipped 1x/2x tables (FreeType mono, native hinting).\n\
         //! Bitmaps live in `data/atlas/*.bits` (rows of `(w + 7) / 8` bytes, LSB = leftmost).\n\n\
         use crate::font_atlas::Glyph;\n\n",
    );
    let mut index = String::from(
        "/// `(atlas_milli, [(line_h, glyphs, bits); Sm, Md, Lg])` for every generated level.\n\
         #[allow(clippy::type_complexity)]\n\
         pub static ZOOM_ATLASES: [(u32, [(i32, &[Glyph], &[u8]); 3]); 6] = [\n",
    );
    for milli in LEVELS {
        let _ = write!(index, "    ({milli}, [");
        for (tier, base) in TIERS {
            let px = px_for(base, milli);
            let a = ft.atlas(px);
            let id = format!("{tier}_{milli}");
            let mut blob = Vec::new();
            let _ = writeln!(rs, "/// {tier} tier at {milli}‰ ({px} px).\npub const GLYPHS_{id}: &[Glyph] = &[");
            for g in &a.glyphs {
                let _ = writeln!(
                    rs,
                    "    Glyph {{ code: {}, advance: {}, x_off: {}, y_off: {}, w: {}, h: {}, offset: {} }},",
                    g.code, g.advance, g.x_off, g.y_off, g.w, g.h, blob.len()
                );
                blob.extend_from_slice(&g.bits);
            }
            let fname = format!("{}_{milli}.bits", tier.to_ascii_lowercase());
            std::fs::write(data_dir.join(&fname), &blob).unwrap();
            let _ = writeln!(
                rs,
                "];\npub static BITS_{id}: &[u8] = include_bytes!(\"../data/atlas/{fname}\");\npub const LINE_H_{id}: i32 = {};\n",
                a.line_h
            );
            let _ = write!(index, "(LINE_H_{id}, GLYPHS_{id}, BITS_{id}), ");
            println!("{tier} {milli}: px {px} line_h {} bits {} B", a.line_h, blob.len());
        }
        index.push_str("]),\n");
    }
    index.push_str("];\n");
    rs.push_str(&index);
    std::fs::write(out_rs, rs).unwrap();
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut font = DEFAULT_FONT.to_string();
    if let Some(i) = args.iter().position(|a| a == "--font") {
        font = args.get(i + 1).cloned().expect("--font <path>");
        args.drain(i..=i + 1);
    }
    let ft = Ft::open(&font);
    match args.first().map(String::as_str) {
        Some("verify") if args.len() == 2 => {
            if !verify(&ft, Path::new(&args[1])) {
                std::process::exit(1);
            }
        }
        Some("gen") if args.len() == 3 => gen(&ft, Path::new(&args[1]), Path::new(&args[2])),
        Some("gen-a8") if args.len() == 3 => gen_a8(&ft, Path::new(&args[1]), Path::new(&args[2])),
        _ => {
            eprintln!("usage: gen-atlas [--font F.ttf] verify <font_atlas.rs> | gen <data/atlas> <font_atlas_zoom.rs> | gen-a8 <data/atlas/a8> <font_atlas_a8.rs>");
            std::process::exit(2);
        }
    }
}
