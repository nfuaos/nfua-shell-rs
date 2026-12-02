//! Icon guidelines and HTML "Icon pack guide" generator mirroring `nfua_studio/guide.py`.

use crate::catalog::{Catalog, Slot};
use crate::picture;
use crate::store::format_date_today;
use crate::userlayer;
use nfua_common_rs::config;
use std::path::Path;

pub const HOUSE_MARGIN: &str =
    "about 1 px of empty edge at 16 px (about 6 %), the same on every side";

pub fn kind_of(slot: &Slot) -> &'static str {
    if slot.id.ends_with(".app") {
        "app"
    } else if slot.tint {
        "glyph"
    } else {
        "picture"
    }
}

pub fn guidelines(slot: &Slot) -> Vec<(&'static str, String)> {
    let dev = picture::device_sizes(&slot.sizes);
    let small = slot.sizes.iter().copied().min().unwrap_or(16);
    let s100 = slot
        .sizes
        .iter()
        .map(|z| z.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let s200 = slot
        .sizes
        .iter()
        .map(|z| (z * 2).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let dev_s = dev
        .iter()
        .map(|z| z.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let max_dev = dev.iter().copied().max().unwrap_or(32);

    let mut out = vec![
        (
            "Shows",
            if slot.where_text.is_empty() {
                "-".to_string()
            } else {
                slot.where_text.clone()
            },
        ),
        ("Drawn at", format!("{s100} px at 100 %; {s200} px at 200 %")),
        (
            "Best format",
            format!(
                "One SVG (sharp at every size). Else PNGs for each of {dev_s} px; at least one of {max_dev} px so nothing is scaled up."
            ),
        ),
    ];

    if slot.tint {
        out.push((
            "Colour",
            "Recoloured at paint time to the text or accent colour of light and dark mode: draw it in ONE colour on a transparent background (an SVG with currentColor is best, in a svg-tintable folder of a set)."
                .to_string(),
        ));
    } else if kind_of(slot) == "app" {
        out.push((
            "Colour",
            "Full colour. It sits on light and dark backgrounds (taskbar, Start menu, title bars): check both; a thin darker edge keeps light shapes visible on white."
                .to_string(),
        ));
    } else {
        out.push((
            "Colour",
            "Drawn as it is (not recoloured): full colour allowed; it must read on light and on dark."
                .to_string(),
        ));
    }
    out.push((
        "Shape",
        format!("Square canvas, transparent background, {HOUSE_MARGIN}."),
    ));
    if small <= 20 {
        out.push((
            "Small sizes",
            format!(
                "At {small} px every stroke is 1 or 2 whole pixels: keep it simple, align lines to the pixel grid, leave out fine detail."
            ),
        ));
    }
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

const PACK_LAYOUT: &str = r#"my-pack/
  nfua-icon-pack.json          the pack's list (below)
  icons/<slot id>/<name>.svg    one SVG per slot, or
  icons/<slot id>/<name>_16.png, <name>_32.png ...   a PNG per size, or a set layout:
  icons/<slot id>/svg/<name>.svg, svg-tintable/<name>.svg, png-full/<name>_<size>.png"#;

const PACK_JSON: &str = r#"{"format": 1,
 "kind": "nfua-icon-pack",
 "name": "My icons",
 "author": "",
 "slots": {
   "calc.app":    {"icon": "icons/calc.app/calculator"},
   "symbol.back": {"icon": "icons/symbol.back/back", "tint": true}
 }}"#;

pub fn guide_html(cat: &Catalog, made_opt: Option<&str>) -> String {
    let made = made_opt
        .map(String::from)
        .unwrap_or_else(format_date_today);
    let choices = userlayer::user_choices();
    let counts = cat.counts(&choices);
    let mut rows = Vec::new();
    for (key, title, srcs) in cat.areas() {
        rows.push(format!(
            "<h2 id=\"{}\">{}</h2>",
            escape_html(key),
            escape_html(title)
        ));
        for src in srcs {
            let slots: Vec<&Slot> = src.order.iter().filter_map(|sid| cat.get(sid)).collect();
            if slots.is_empty() {
                continue;
            }
            rows.push(format!(
                "<h3>{} <small>({})</small></h3>",
                escape_html(&src.title),
                slots.len()
            ));
            rows.push(
                "<table><tr><th>Slot</th><th>Where it shows</th><th>Sizes (100 %)</th><th>200 %</th><th>Colour</th></tr>"
                    .to_string(),
            );
            for s in slots {
                let s100 = s
                    .sizes
                    .iter()
                    .map(|z| z.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let s200 = s
                    .sizes
                    .iter()
                    .map(|z| (z * 2).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let col = if s.tint {
                    "one colour, recoloured"
                } else {
                    "full colour"
                };
                rows.push(format!(
                    "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    escape_html(&s.id),
                    escape_html(&s.where_text),
                    s100,
                    s200,
                    col
                ));
            }
            rows.push("</table>".to_string());
        }
    }

    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Icon pack guide</title>
<style>
:root {{ --bg:#ffffff; --fg:#1b1b1b; --dim:#5d5d5d; --line:#d9d9d9; --code:#f3f3f3; }}
@media (prefers-color-scheme: dark) {{ :root {{ --bg:#1f1f1f; --fg:#f0f0f0; --dim:#b4b4b4; --line:#3d3d3d; --code:#2b2b2b; }} }}
body {{ background:var(--bg); color:var(--fg); font-family:sans-serif; margin:0 auto; max-width:1100px; padding:16px; line-height:1.45; }}
h1 {{ margin-bottom:0; }} .dim, small {{ color:var(--dim); }}
table {{ border-collapse:collapse; width:100%; margin:6px 0 18px; font-size:14px; }}
th, td {{ border-bottom:1px solid var(--line); text-align:left; padding:4px 8px; vertical-align:top; }}
code, pre {{ background:var(--code); padding:1px 4px; border-radius:3px; }}
pre {{ padding:8px; overflow-x:auto; }}
td:nth-child(2) {{ width:45%; }}
</style></head><body>
<h1>Icon pack guide</h1>
<p class="dim">Made by NFUA Studio on {made}: {slots} icon places in {manifests} lists.</p>
<h2>What every icon needs</h2>
<ul>
<li><b>Format.</b> One SVG per icon is best: it stays sharp at every size and scale. PNG works too: make one per size the place draws (both the 100 % and the 200 % size), or at least one as large as the largest size, so nothing is scaled up.</li>
<li><b>Canvas.</b> Square, transparent background, {margin}.</li>
<li><b>Recoloured places</b> (marked "one colour" below) take the text or accent colour of light and dark mode at paint time: draw them in a single colour. An SVG with <code>currentColor</code> in a <code>svg-tintable</code> folder is best.</li>
<li><b>Full-colour places</b> are drawn as they are: check them on white and on a dark background.</li>
<li><b>Small sizes</b> (16 and 20 px): whole-pixel strokes, simple shapes, no fine detail.</li>
<li>The screen scale is 100 % or 200 %: every size below is drawn twice as large at 200 %.</li>
</ul>
<h2>Making a pack</h2>
<pre>{layout}</pre>
<p>The list names, for each slot id, the icon in the pack (a file, or a folder plus a name; the size is picked when drawing). <code>"tint"</code> is optional: <code>false</code> keeps a colour picture on a place that is normally recoloured.</p>
<pre>{json}</pre>
<p>A pack is a folder or a .zip of that folder. Import it in NFUA Studio (Icons, Import pack): it shows every icon with its warnings before anything is saved, and one click puts the previous icons back.</p>
<h2>Every icon place</h2>
{rows}
</body></html>
"#,
        made = escape_html(&made),
        slots = counts.get("slots").copied().unwrap_or(0),
        manifests = counts.get("manifests").copied().unwrap_or(0),
        margin = escape_html(HOUSE_MARGIN),
        layout = escape_html(PACK_LAYOUT),
        json = escape_html(PACK_JSON),
        rows = rows.join("\n"),
    )
}

pub fn write_guide(cat: &Catalog, path: &Path) -> Result<(), String> {
    config::atomic_write_text(path, &guide_html(cat, None)).map_err(|e| e.to_string())
}
