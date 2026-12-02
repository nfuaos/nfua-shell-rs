//! `nfua-pdf`: fast native PDF viewer.
//!
//! Pages are rasterized by `pdftoppm` into a pipe on background threads, decoded straight into
//! BGRA and kept in a small LRU cache. The X11 thread only copies finished pixels.

pub mod pdf;
pub mod viewer;
pub mod window;
pub mod worker;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{self, detect_scale_strict, ShmSurface};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::xdnd::parse_uri_list;
use serde_json::json;

use crate::viewer::Viewer;
use crate::worker::Notifier;

const SHOT_TIMEOUT: Duration = Duration::from_secs(20);

const HELP: &str = "\
nfua-pdf - PDF viewer

Usage: nfua-pdf [FILE.pdf] [--page N] [--shot FILE.png]

  --page N       Open at page N
  --shot FILE    Render one frame to a PNG without opening a window, then exit
  --help         Show this help
  --version      Show the version

Keys:
  Ctrl+O open, Ctrl+P print, Ctrl+F find (Enter / Shift+Enter / F3 for the matches)
  Page Up / Page Down / Space / arrows / Home / End to move
  Ctrl+Wheel, Ctrl++ / Ctrl+- / Ctrl+0 to zoom, drag to pan
  Ctrl+R rotate, Ctrl+I invert, F11 fullscreen, Esc close, Ctrl+Q quit";

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    file: Option<PathBuf>,
    page: u32,
    shot: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut opts = Options {
        page: 1,
        ..Options::default()
    };
    let mut only_files = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--" if !only_files => only_files = true,
            "--page" if !only_files => {
                opts.page = it
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|&n| n > 0)
                    .ok_or("--page needs a page number")?;
            }
            "--shot" if !only_files => {
                opts.shot = Some(it.next().map(PathBuf::from).ok_or("--shot needs a file name")?);
            }
            s if !only_files && s.len() > 1 && s.starts_with('-') => {
                return Err(format!("unknown option {s} (try --help)"));
            }
            s if opts.file.is_none() => {
                // File managers may pass a file:// address instead of a path.
                let from_uri = parse_uri_list(s).into_iter().next();
                opts.file = Some(from_uri.unwrap_or_else(|| PathBuf::from(s)));
            }
            _ => return Err("only one file can be opened at a time".to_string()),
        }
    }
    Ok(opts)
}

/// Entry point for the multi-call binary. `args` does not contain the program name.
pub fn run_entry(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return 0;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-pdf {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("nfua-pdf: {e}");
            return 2;
        }
    };
    shm_surface::configure_glibc_allocator();
    let result = match &opts.shot {
        Some(shot) => take_shot(opts.file.as_deref(), opts.page, shot),
        None => window::run(opts.file.as_deref(), opts.page),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("nfua-pdf: {e}");
            1
        }
    }
}

/// Applet entry used by the multi-call binary's dispatch table and by `main.rs`.
pub fn __nfua_applet_main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    ExitCode::from(run_entry(&args) as u8)
}

/// Render one frame offscreen (no X11 connection) and print a short JSON report.
fn take_shot(file: Option<&Path>, page: u32, shot: &Path) -> Result<(), String> {
    let started = Instant::now();
    let scale = detect_scale_strict(None, 0);
    let text = TextEngine::new(None).ok_or("no usable font found")?;
    let (notifier, events, _wake) = Notifier::new().map_err(|e| format!("wake socket: {e}"))?;
    let w = (1000.0 * scale).round() as i32;
    let h = (760.0 * scale).round() as i32;
    let mut viewer = Viewer::new(text, notifier, scale, w, h);
    if let Some(path) = file {
        viewer.open(path, page);
        while !viewer.settled() {
            let left = SHOT_TIMEOUT.saturating_sub(started.elapsed());
            let ev = events
                .recv_timeout(left)
                .map_err(|_| "timed out while rendering the page".to_string())?;
            viewer.on_event(ev);
        }
    }
    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
    viewer.render(&mut surf);
    surf.save_png(shot)?;
    let (page, pages) = viewer.position();
    println!(
        "{}",
        json!({
            "shot": shot.to_string_lossy(),
            "width": w,
            "height": h,
            "page": page,
            "pages": pages,
            "ready_ms": started.elapsed().as_millis() as u64,
            "error": viewer.last_error(),
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::{PageCache, Pixmap};
    use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
    use nfua_common_rs::theme::contrast_ratio_rgb;

    fn pixmap(bytes: usize) -> Pixmap {
        Pixmap {
            w: (bytes / 4) as u32,
            h: 1,
            bgra: vec![255; bytes],
            inverted: false,
        }
    }

    #[test]
    fn test_parse_ppm_p6_and_invert() {
        let mut data = b"P6\n# made by a test\n2 # width\n2\n255\n".to_vec();
        data.extend_from_slice(&[255, 255, 255, 0, 0, 0, 255, 0, 0, 200, 100, 50]);
        let mut pix = pdf::parse_ppm_p6(&data).expect("valid PPM");
        assert_eq!((pix.w, pix.h), (2, 2));
        let original = vec![
            255, 255, 255, 255, // white
            0, 0, 0, 255, // black
            0, 0, 255, 255, // red
            50, 100, 200, 255, // orange
        ];
        assert_eq!(pix.bgra, original);

        pdf::invert_bgra(&mut pix.bgra);
        assert_eq!(
            pix.bgra,
            vec![
                0, 0, 0, 255, // white paper turns black
                255, 255, 255, 255, // black text turns white
                0, 0, 255, 255, // pure red keeps its lightness and hue
                55, 105, 205, 255,
            ]
        );
        pdf::invert_bgra(&mut pix.bgra);
        assert_eq!(pix.bgra, original, "inverting twice restores the page");

        // A pixel value that looks like whitespace right after the header is data.
        let tricky = pdf::parse_ppm_p6(b"P6 1 1 255\n\n\n\n").expect("valid PPM");
        assert_eq!(tricky.bgra, vec![10, 10, 10, 255]);

        assert!(pdf::parse_ppm_p6(&data[..data.len() - 1]).is_none(), "truncated");
        assert!(pdf::parse_ppm_p6(b"P5\n1 1\n255\n\0\0\0").is_none(), "grey map");
        assert!(pdf::parse_ppm_p6(b"P6\n1 1\n65535\n\0\0\0\0\0\0").is_none(), "16 bit");
        assert!(pdf::parse_ppm_p6(b"P6\n0 1\n255\n").is_none(), "empty");
        assert!(pdf::parse_ppm_p6(b"").is_none());
    }

    #[test]
    fn test_rotate_clockwise() {
        // One row: A B  ->  90: A over B, 180: B A, 270: B over A
        let pix = Pixmap {
            w: 2,
            h: 1,
            bgra: vec![1, 1, 1, 255, 2, 2, 2, 255],
            inverted: false,
        };
        let first = |p: &Pixmap| (p.w, p.h, p.bgra[0]);
        assert_eq!(first(&pdf::rotate_cw(pix.clone(), 0)), (2, 1, 1));
        assert_eq!(first(&pdf::rotate_cw(pix.clone(), 1)), (1, 2, 1));
        assert_eq!(first(&pdf::rotate_cw(pix.clone(), 2)), (2, 1, 2));
        assert_eq!(first(&pdf::rotate_cw(pix, 3)), (1, 2, 2));
    }

    #[test]
    fn test_parse_pdfinfo_output() {
        let out = "Title:           Annual Report: Part 2\n\
                   Producer:        Example\n\
                   Pages:           42\n\
                   Encrypted:       no\n\
                   Page size:       595.276 x 841.89 pts (A4)\n\
                   Page rot:        0\n\
                   File size:       12345 bytes\n";
        let info = pdf::parse_pdfinfo(out).expect("valid output");
        assert_eq!(info.pages, 42);
        assert_eq!(info.title, "Annual Report: Part 2");
        assert!((info.page_w_pt - 595.276).abs() < 0.01);
        assert!((info.page_h_pt - 841.89).abs() < 0.01);

        // A page stored sideways is reported as displayed, and a title cannot fake the count.
        let turned = "Title: x\nPages: 999\nPages: 3\nPage size: 612 x 792 pts (letter)\nPage rot: 90\n";
        let info = pdf::parse_pdfinfo(turned).expect("valid output");
        assert_eq!((info.pages, info.page_w_pt, info.page_h_pt), (3, 792.0, 612.0));

        assert!(pdf::parse_pdfinfo("Title: x\nPages: 0\nPage size: 1 x 1 pts\n").is_none());
        assert!(pdf::parse_pdfinfo("Pages: 3\n").is_none());

        let sizes = pdf::parse_page_sizes(
            "Page    1 size: 612 x 792 pts (letter)\nPage    1 rot:  0\n\
             Page    3 size: 100 x 200 pts\nPage    3 rot:  270\nPage 9 size: 5 x 5 pts\n",
            3,
            (612.0, 792.0),
        );
        assert_eq!(sizes, vec![(612.0, 792.0), (612.0, 792.0), (200.0, 100.0)]);
    }

    #[test]
    fn test_search_page_matches_case_insensitive() {
        let pages: Vec<String> = ["Hello World\nhello  again", "nothing here", "Привіт,\nСВІТЕ! HELLO\nWORLD"]
            .iter()
            .map(|p| pdf::fold_text(p))
            .collect();
        assert_eq!(pdf::search_folded(&pages, "hello"), vec![1, 1, 3]);
        assert_eq!(pdf::search_folded(&pages, "hello world"), vec![1, 3], "across a line break");
        assert_eq!(pdf::search_folded(&pages, "привіт, світе"), vec![3]);
        assert!(pdf::search_folded(&pages, "missing").is_empty());
        assert!(pdf::search_folded(&pages, "  ").is_empty());
    }

    #[test]
    fn test_lru_page_cache_eviction_and_generation_invalidation() {
        let mut cache = PageCache::new(3, 1 << 20);
        let generation = cache.generation();
        for page in [1, 2, 3] {
            assert!(cache.insert(generation, 0, page, pixmap(4), 10));
        }
        // Page 1 was used again, so page 2 is the oldest one.
        assert!(cache.lookup(1, 0).is_some_and(|(_, exact)| exact));
        assert!(cache.insert(generation, 0, 10, pixmap(4), 10));
        assert!(cache.has_current(1) && cache.has_current(3) && cache.has_current(10));
        assert!(!cache.has_current(2));

        // Old generations stay as previews only, and late results for them are refused.
        let newer = cache.bump_generation();
        assert!(!cache.has_current(10));
        assert!(cache.lookup(10, 0).is_some_and(|(_, exact)| !exact));
        assert!(cache.lookup(10, 1).is_none(), "a preview never has the wrong rotation");
        assert!(!cache.insert(generation, 0, 10, pixmap(4), 10));
        assert!(cache.insert(newer, 0, 10, pixmap(4), 10));
        assert!(cache.has_current(10));

        cache.clear();
        assert!(cache.lookup(10, 0).is_none());
        assert!(!cache.insert(newer, 0, 10, pixmap(4), 10), "late page of the closed document");

        // Over the byte budget the viewed page and its neighbours survive, others go.
        let mut small = PageCache::new(12, 100);
        let generation = small.generation();
        for page in [20, 4, 6, 5] {
            assert!(small.insert(generation, 0, page, pixmap(40), 5));
        }
        assert!(small.has_current(4) && small.has_current(5) && small.has_current(6));
        assert!(!small.has_current(20));
    }

    #[test]
    fn test_zoom_fit_width_and_fit_page_dpi_clamping() {
        // 612 pt at 96 DPI are 816 px.
        assert!((pdf::fit_width_zoom(612.0, 816, 1.0) - 1.0).abs() < 1e-4);
        assert!((pdf::fit_width_zoom(612.0, 1632, 2.0) - 1.0).abs() < 1e-4);
        assert_eq!(pdf::fit_width_zoom(612.0, 10, 1.0), pdf::MIN_ZOOM);
        assert_eq!(pdf::fit_width_zoom(10.0, 5000, 1.0), pdf::MAX_ZOOM);
        // 792 pt are 1056 px: height limits the page here.
        let fit = pdf::fit_page_zoom((612.0, 792.0), (816, 528), 1.0);
        assert!((fit - 0.5).abs() < 1e-4);

        assert_eq!(pdf::dpi_for_zoom(1.0, 2.0), 192.0);
        assert_eq!(pdf::dpi_for_zoom(99.0, 1.0), 384.0);
        assert_eq!(pdf::dpi_for_zoom(0.01, 1.0), 24.0);
        assert_eq!(pdf::page_px((612.0, 792.0), 72.0), (612, 792));

        // Normal pages keep their resolution, posters are capped.
        assert_eq!(pdf::raster_dpi((595.0, 842.0), 768.0), 768.0);
        let poster = (5000.0, 5000.0);
        let dpi = pdf::raster_dpi(poster, 768.0);
        let (w, h) = pdf::page_px(poster, dpi);
        assert!(dpi < 768.0 && w as f32 * h as f32 <= pdf::MAX_RASTER_PX * 1.001);

        assert_eq!(pdf::step_zoom(1.0, 1), 1.1);
        assert_eq!(pdf::step_zoom(1.0, -1), 0.9);
        assert_eq!(pdf::step_zoom(0.94, 1), 1.0);
        assert_eq!(pdf::step_zoom(4.0, 1), 4.0);
        assert_eq!(pdf::step_zoom(0.25, -1), 0.25);
    }

    #[test]
    fn test_contrast_dark_light_black_white_accents() {
        for is_light in [false, true] {
            for accent in ["#000000", "#ffffff", "#0078d7", "#ffd700", "#00b7c3", "#e81123"] {
                let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, accent);
                for bar in [tok.sidebar, tok.card] {
                    for (active, hover) in [(false, false), (false, true), (true, false)] {
                        let (fill, ink) = viewer::button_colors(&tok, bar, active, hover, true);
                        let ratio = contrast_ratio_rgb(ink, fill.unwrap_or(bar));
                        assert!(
                            ratio >= 4.3,
                            "accent {accent} light={is_light} active={active} hover={hover}: {ratio}"
                        );
                        if active {
                            assert!(contrast_ratio_rgb(fill.unwrap_or(bar), bar) >= 3.0);
                        }
                    }
                    let (_, muted) = viewer::button_colors(&tok, bar, false, false, false);
                    assert!(contrast_ratio_rgb(muted, bar) >= 3.0);
                }
            }
        }
    }

    #[test]
    fn test_parse_args() {
        let parse = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            parse_args(&owned)
        };
        assert_eq!(parse(&[]).unwrap(), Options { file: None, page: 1, shot: None });
        let opts = parse(&["--page", "7", "file:///tmp/a%20b.pdf", "--shot", "out.png"]).unwrap();
        assert_eq!(opts.file, Some(PathBuf::from("/tmp/a b.pdf")));
        assert_eq!(opts.page, 7);
        assert_eq!(opts.shot, Some(PathBuf::from("out.png")));
        assert_eq!(parse(&["--", "--page"]).unwrap().file, Some(PathBuf::from("--page")));
        assert!(parse(&["--page", "0"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["a.pdf", "b.pdf"]).is_err());
    }

    #[test]
    fn test_typed_characters_latin_and_cyrillic() {
        for (sym, want) in [
            (0x61, 'a'),
            (0x06c1, 'а'),
            (0x06df, 'ъ'),
            (0x06e0, 'Ю'),
            (0x06ff, 'Ъ'),
            (0x06d8, 'ь'),
            (0x06a7, 'ї'),
            (0x06bd, 'Ґ'),
            (0x0100_0491, 'ґ'),
        ] {
            assert_eq!(window::keysym_to_char(sym), Some(want), "keysym {sym:#x}");
        }
        assert_eq!(window::keysym_to_char(0xff0d), None);
    }

    #[test]
    fn test_document_icon_is_opaque_inside_and_clear_outside() {
        for size in [16u32, 32, 48, 64] {
            let icon = viewer::document_icon(size);
            assert_eq!((icon.w, icon.h), (size, size));
            assert_eq!(icon.rgba.len(), (size * size * 4) as usize);
            assert_eq!(icon.rgba[3], 0, "corner is transparent");
            let red = icon.rgba.chunks_exact(4).filter(|p| *p == [0xd9, 0x2d, 0x20, 255]).count();
            assert!(red > 0, "red band at {size}px");
        }
    }
}
