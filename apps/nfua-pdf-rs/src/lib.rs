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

use nfua_common_rs::i18n;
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
  Ctrl+R rotate clockwise, Ctrl+Shift+R counter-clockwise, Ctrl+I invert
  F11 fullscreen, Esc close, Ctrl+Q quit";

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
    let _ = i18n::reload_active_locale();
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

    /// `pdftotext -bbox` style page with one word per `(text, x0, y0, x1, y1)`.
    fn bbox_page(words: &[(&str, f32, f32, f32, f32)]) -> String {
        let mut out = String::from("  <page width=\"612.000000\" height=\"792.000000\">\n");
        for (w, x0, y0, x1, y1) in words {
            out += &format!("    <word xMin=\"{x0}\" yMin=\"{y0}\" xMax=\"{x1}\" yMax=\"{y1}\">{w}</word>\n");
        }
        out + "  </page>\n"
    }

    #[test]
    fn test_search_page_matches_case_insensitive() {
        let doc = format!(
            "<!DOCTYPE html><html><head><title></title></head><body><doc>\n{}{}{}{}</doc></body></html>",
            bbox_page(&[("Hello", 10.0, 10.0, 40.0, 20.0), ("World", 45.0, 10.0, 80.0, 20.0),
                        ("hello", 10.0, 30.0, 40.0, 40.0), ("again", 45.0, 30.0, 80.0, 40.0)]),
            bbox_page(&[("nothing", 1.0, 1.0, 2.0, 2.0), ("here", 3.0, 1.0, 4.0, 2.0)]),
            bbox_page(&[("Привіт,", 10.0, 10.0, 50.0, 20.0), ("СВІТЕ!", 55.0, 10.0, 90.0, 20.0),
                        ("HELLO", 10.0, 30.0, 40.0, 40.0), ("WORLD", 10.0, 50.0, 40.0, 60.0)]),
            bbox_page(&[("R&amp;D", 1.0, 1.0, 5.0, 2.0), ("&lt;tag&gt;", 6.0, 1.0, 9.0, 2.0),
                        ("caf&#233;", 10.0, 1.0, 12.0, 2.0), ("&bogus;x", 13.0, 1.0, 14.0, 2.0)]),
        );
        let pages = pdf::parse_bbox_pages(&doc);
        assert_eq!(pages.len(), 4, "a page without matches still counts");
        let on = |q: &str| pdf::search_words(&pages, q).iter().map(|m| m.page).collect::<Vec<_>>();
        assert_eq!(on("hello"), vec![1, 1, 3]);
        assert_eq!(on("hello world"), vec![1, 3], "across a line break");
        assert_eq!(on("привіт, світе"), vec![3]);
        assert_eq!(on("r&d <tag> café &bogus;x"), vec![4], "entities are decoded");
        assert!(on("missing").is_empty());
        assert!(on("  ").is_empty());

        // Every match carries the boxes of the words it touches, for the highlight.
        let hits = pdf::search_words(&pages, "lo wor");
        assert_eq!(hits[0].rects, vec![[10.0, 10.0, 40.0, 20.0], [45.0, 10.0, 80.0, 20.0]]);
        assert_eq!(hits[1].rects, vec![[10.0, 30.0, 40.0, 40.0], [10.0, 50.0, 40.0, 60.0]]);
        assert_eq!(pdf::search_words(&pages, "gai")[0].rects, vec![[45.0, 30.0, 80.0, 40.0]]);

        // Broken or cut output never panics.
        for cut in [doc.len() / 3, doc.len() / 2, doc.len() - 9] {
            let mut at = cut;
            while !doc.is_char_boundary(at) {
                at -= 1;
            }
            let _ = pdf::parse_bbox_pages(&doc[..at]);
        }
        assert!(pdf::parse_bbox_pages("").is_empty());
        let odd = pdf::parse_bbox_pages("<page><word xMin=\"x\">a</word><word xMin=\"1\" yMin=\"1\" xMax=\"2\" yMax=\"2\">&#xD800;&amp</word>");
        assert_eq!(odd.len(), 1);
        assert_eq!(odd[0].text, "&#xd800;&amp", "bad numbers and boxes are skipped, odd entities kept");
    }

    #[test]
    fn test_match_boxes_follow_the_user_rotation() {
        // A box in the top left corner of a 100 x 200 pt page.
        let rect = [10.0, 20.0, 30.0, 40.0];
        let size = (100.0, 200.0);
        let close = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5);
        assert!(close(pdf::rotate_unit_rect(rect, size, 0), [0.1, 0.1, 0.3, 0.2]));
        // Clockwise: the top left corner moves to the top right.
        assert!(close(pdf::rotate_unit_rect(rect, size, 1), [0.8, 0.1, 0.9, 0.3]));
        assert!(close(pdf::rotate_unit_rect(rect, size, 2), [0.7, 0.8, 0.9, 0.9]));
        assert!(close(pdf::rotate_unit_rect(rect, size, 3), [0.1, 0.7, 0.2, 0.9]));
        assert!(close(pdf::rotate_unit_rect(rect, size, 4), pdf::rotate_unit_rect(rect, size, 0)));
    }

    #[test]
    fn test_lru_page_cache_eviction_and_generation_invalidation() {
        let mut cache = PageCache::new(3, 1 << 20);
        let generation = cache.generation();
        for page in [8, 12, 10] {
            assert!(cache.insert(generation, 0, page, pixmap(4), (10, 10)));
        }
        // Pages 8 and 12 are equally far from the viewport; 8 was used again, so 12 goes.
        assert!(cache.lookup(8, 0).is_some_and(|(_, exact)| exact));
        assert!(cache.insert(generation, 0, 9, pixmap(4), (10, 10)));
        assert!(cache.has_current(8) && cache.has_current(9) && cache.has_current(10));
        assert!(!cache.has_current(12));

        // Old generations stay as previews only, and late results for them are refused.
        let newer = cache.bump_generation();
        assert!(!cache.has_current(10));
        assert!(cache.lookup(10, 0).is_some_and(|(_, exact)| !exact));
        assert!(cache.lookup(10, 1).is_none(), "a preview never has the wrong rotation");
        assert!(!cache.insert(generation, 0, 10, pixmap(4), (10, 10)));
        assert!(cache.insert(newer, 0, 10, pixmap(4), (10, 10)));
        assert!(cache.has_current(10));

        cache.clear();
        assert!(cache.lookup(10, 0).is_none());
        assert!(!cache.insert(newer, 0, 10, pixmap(4), (10, 10)), "late page of the closed document");

        // Over the byte budget the off-screen page goes first; the ceiling holds even when the
        // visible pages alone do not fit.
        let mut small = PageCache::new(12, 100);
        let generation = small.generation();
        for page in [20, 4, 6, 5] {
            assert!(small.insert(generation, 0, page, pixmap(40), (4, 6)));
            assert!(small.bytes_used() <= 100);
        }
        assert!(!small.has_current(20));
        assert!(small.has_current(5), "the newest raster stays");
        assert_eq!([4, 5, 6].iter().filter(|&&p| small.has_current(p)).count(), 2);
    }

    #[test]
    fn test_page_cache_evicts_farthest_from_viewport_not_the_next_page() {
        // Room for 5 rasters: visible 10-11, prefetch 12, 13, 9 and a far page 2.
        let mut cache = PageCache::new(24, 5 * 40);
        let generation = cache.generation();
        for page in [2, 10, 11, 12, 13] {
            assert!(cache.insert(generation, 0, page, pixmap(40), (10, 11)));
        }
        assert!(cache.insert(generation, 0, 9, pixmap(40), (10, 11)));
        // The far page goes first, never the next page in reading order.
        assert!(!cache.has_current(2));
        for page in [9, 10, 11, 12, 13] {
            assert!(cache.has_current(page), "page {page}");
        }
        // One more prefetch: 13 (distance 2) goes before 12 or 9 (distance 1).
        assert!(cache.insert(generation, 0, 8, pixmap(40), (10, 11)));
        assert!(!cache.has_current(13), "equal distance: the least recently used goes");
        assert!(cache.has_current(8) && cache.has_current(9) && cache.has_current(12));
    }

    #[test]
    fn test_page_cache_never_evicts_visible_pages_and_settles_with_many_tiny_pages() {
        // 30 tiny pages on screen at once, more than the 24-page limit.
        let mut cache = PageCache::new(24, 1 << 20);
        let generation = cache.generation();
        for page in 1..=30 {
            assert!(cache.insert(generation, 0, page, pixmap(2), (1, 30)));
        }
        assert!((1..=30).all(|p| cache.has_current(p)), "visible pages were evicted");
        // A byte ceiling that cannot hold every visible page is still never exceeded: the
        // newest raster stays, an older on-screen one goes and is reported for a new plan.
        let mut tight = PageCache::new(4, 100);
        let generation = tight.generation();
        for page in 5..=6 {
            assert!(tight.insert(generation, 0, page, pixmap(40), (5, 8)));
        }
        assert!(!tight.take_dropped_visible());
        for page in 7..=8 {
            assert!(tight.insert(generation, 0, page, pixmap(40), (5, 8)));
            assert!(tight.bytes_used() <= 100, "{}", tight.bytes_used());
            assert!(tight.has_current(page));
        }
        assert!(tight.take_dropped_visible());
        assert!(!tight.take_dropped_visible(), "reported once");
        assert_eq!((5..=8).filter(|&p| tight.has_current(p)).count(), 2);
    }

    #[test]
    fn test_page_cache_byte_ceiling_is_strict_for_a_giant_visible_page() {
        let mut cache = PageCache::new(24, 1000);
        let g1 = cache.generation();
        // A stale preview of on-screen page 5 and a current on-screen page 4.
        assert!(cache.insert(g1, 0, 5, pixmap(300), (3, 5)));
        let g2 = cache.bump_generation();
        assert!(cache.insert(g2, 0, 4, pixmap(300), (3, 5)));
        assert_eq!(cache.current_target(4), Some((75, 1)));
        assert_eq!(cache.current_target(5), None, "only a stale preview");
        // A giant raster of on-screen page 3: the stale preview goes before current page 4.
        assert!(cache.insert_target(g2, 0, 3, (10, 60), pixmap(600), (3, 5)));
        assert_eq!(cache.bytes_used(), 900);
        assert_eq!(cache.current_target(3), Some((10, 60)));
        assert!(cache.lookup(5, 0).is_none());
        assert!(!cache.take_dropped_visible(), "no current raster was dropped");
        // Larger than the ceiling on its own: refused, nothing else is lost.
        assert!(!cache.insert_target(g2, 0, 5, (100, 100), pixmap(1001), (3, 5)));
        assert_eq!(cache.bytes_used(), 900);
        // Page 5 does not fit next to pages 3 and 4: the largest other one (3) goes.
        assert!(cache.insert_target(g2, 0, 5, (10, 50), pixmap(500), (3, 5)));
        assert!(cache.bytes_used() <= 1000, "{}", cache.bytes_used());
        assert!(cache.has_current(5) && cache.has_current(4) && !cache.has_current(3));
        assert!(cache.take_dropped_visible());
    }

    #[test]
    fn test_page_cache_older_generation_goes_before_near_current_pages() {
        let mut cache = PageCache::new(24, 3 * 40);
        let g1 = cache.generation();
        assert!(cache.insert(g1, 0, 3, pixmap(40), (3, 3)));
        let g2 = cache.bump_generation();
        assert!(cache.insert(g2, 0, 1, pixmap(40), (1, 1)));
        assert!(cache.insert(g2, 0, 2, pixmap(40), (1, 1)));
        assert!(cache.insert(g2, 0, 9, pixmap(40), (1, 1)));
        // The stale-generation preview (page 3) goes first, although page 9 is farther away.
        assert!(cache.lookup(3, 0).is_none());
        assert!(cache.has_current(9));
    }

    #[test]
    fn test_zoom_fit_width_and_fit_page_dpi_clamping() {
        // 612 pt at 96 DPI are 816 px.
        assert!((pdf::fit_width_zoom(612.0, 816, 1.0) - 1.0).abs() < 1e-4);
        assert!((pdf::fit_width_zoom(612.0, 1632, 2.0) - 1.0).abs() < 1e-4);
        assert_eq!(pdf::fit_width_zoom(612.0, 1, 1.0), pdf::MIN_FIT_ZOOM);
        // Regression: a fitted page shrinks below the smallest zoom step, so it still fits a
        // window at its minimum size (480 x 320 at 200 %: 496 px left for the page height).
        let fit = pdf::fit_page_zoom((612.0, 792.0), (896, 496), 2.0);
        assert!(fit < pdf::MIN_ZOOM && pdf::page_px((612.0, 792.0), pdf::dpi_for_zoom(fit, 2.0)).1 <= 496);
        assert_eq!(pdf::fit_width_zoom(10.0, 5000, 1.0), pdf::MAX_ZOOM);
        // 792 pt are 1056 px: height limits the page here.
        let fit = pdf::fit_page_zoom((612.0, 792.0), (816, 528), 1.0);
        assert!((fit - 0.5).abs() < 1e-4);

        assert_eq!(pdf::dpi_for_zoom(1.0, 2.0), 192.0);
        assert_eq!(pdf::dpi_for_zoom(99.0, 1.0), 384.0);
        assert!((pdf::dpi_for_zoom(0.01, 1.0) - 96.0 * pdf::MIN_FIT_ZOOM).abs() < 1e-4);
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
        // Zooming out of a page fitted below the smallest step must not make it bigger.
        assert_eq!(pdf::step_zoom(0.12, -1), 0.12);
        assert_eq!(pdf::step_zoom(0.12, 1), 0.25);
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
    fn test_typed_characters_follow_the_active_layout() {
        use nfua_common_rs::xkb::{CoreKeymap, DEFAULT_LEVEL3_MASK};
        // Keycodes 10.. with `us,ua` columns: G1L1 G1L2 G2L1 G2L2 G1L3 G1L4.
        let map = CoreKeymap::from_parts(
            10,
            6,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, 0, 0, // a A ф Ф
                0x75, 0x55, 0x06c7, 0x06e7, 0x0100_0491, 0x0100_0490, // u U г Г (AltGr ґ Ґ)
                0x73, 0x53, 0x06a6, 0x06b6, 0, 0, // s S і І
                0xff9c, 0xffb1, 0, 0, 0, 0, // KP_End / KP_1
                0xff0d, 0, 0, 0, 0, 0, // Return
            ],
        );
        let keys = window::TextKeys::from_parts(map, DEFAULT_LEVEL3_MASK);
        let (shift, caps, num, altgr, ua) = (1u16, 1 << 1, 1 << 4, 1 << 7, 1 << 13);
        for (code, state, want) in [
            (10, 0, Some('a')),
            (10, shift, Some('A')),
            (10, caps, Some('A')),
            (10, caps | shift, Some('a')),
            (10, ua, Some('ф')),
            (10, ua | shift, Some('Ф')),
            (11, ua, Some('г')),
            (11, ua | altgr, Some('ґ')),
            (11, ua | altgr | shift, Some('Ґ')),
            (12, ua, Some('і')),
            (12, ua | caps, Some('І')),
            (13, num, Some('1')),
            (13, 0, None),
            (14, 0, None),
            (99, 0, None),
        ] {
            assert_eq!(keys.typed_char(code, state), want, "keycode {code} state {state:#x}");
        }
        // Only the Ukrainian alphabet is decoded from the legacy Cyrillic keysyms.
        for sym in [0x06a3u32, 0x06b3, 0x06d9, 0x06dc, 0x06df, 0x06f9, 0x06fc, 0x06ff, 0x06ae] {
            assert_eq!(nfua_common_rs::xkb::keysym_to_char(sym), None, "keysym {sym:#x}");
        }
        let empty = window::TextKeys::from_parts(CoreKeymap::default(), DEFAULT_LEVEL3_MASK);
        assert_eq!(empty.typed_char(10, 0), None, "no keymap never panics");
    }

    #[test]
    fn test_hostile_word_boxes_stay_on_the_page() {
        // Finite but absurd numbers from a broken `-bbox` dump must not overflow screen maths.
        for rect in [[-1e30, -1e30, 1e30, 1e30], [1e9, 1e9, 2e9, 2e9], [5.0, 5.0, 1.0, 1.0]] {
            for (size, q) in [((612.0, 792.0), 0u8), ((0.0, 0.0), 1), ((1e-9, 1e-9), 3)] {
                let r = pdf::rotate_unit_rect(rect, size, q);
                assert!(r.iter().all(|v| (0.0..=1.0).contains(v)), "{rect:?} {size:?} {q}: {r:?}");
                assert!(r[0] <= r[2] && r[1] <= r[3], "ordered: {r:?}");
            }
        }
        let doc = "<page><word xMin=\"-1e38\" yMin=\"0\" xMax=\"3e38\" yMax=\"1e38\">big</word>";
        let pages = pdf::parse_bbox_pages(doc);
        let hit = &pdf::search_words(&pages, "big")[0];
        let r = pdf::rotate_unit_rect(hit.rects[0], (612.0, 792.0), 2);
        assert_eq!(r, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn test_document_icon_is_opaque_inside_and_clear_outside() {
        for size in [16u32, 32, 48, 64] {
            let icon = viewer::document_icon(size);
            assert_eq!((icon.w, icon.h), (size, size));
            assert_eq!(icon.rgba.len(), (size * size * 4) as usize);
            assert_eq!(icon.rgba[3], 0, "corner is transparent");
            let red = icon.rgba.as_chunks::<4>().0.iter().filter(|p| **p == [0xd9, 0x2d, 0x20, 255]).count();
            assert!(red > 0, "red band at {size}px");
        }
    }

    #[test]
    fn test_i18n_uk_pdf_viewer_labels() {
        let prev = i18n::active_locale();
        let _ = i18n::set_active_locale("uk");
        let title = i18n::tr("PDF Viewer");
        let open = i18n::tr("Open");
        let fit_w = i18n::tr("Fit Width");
        let find_ph = i18n::tr("Find in document");
        let _ = i18n::set_active_locale(&prev);
        assert_eq!(title, "Переглядач PDF");
        assert_eq!(open, "Відкрити");
        assert_eq!(fit_w, "За шириною");
        assert_eq!(find_ph, "Знайти в документі");
    }
}
