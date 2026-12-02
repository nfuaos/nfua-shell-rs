//! Picture inspection, validation, and adoption mirroring `nfua_studio/picture.py`.

use crate::store::{format_timestamp_now, SHORT};
use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{self, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const SET_SUBS: &[&str] = &["svg", "svg-tintable", "png-full", "png-256", "png-32"];
pub const MAX_SVG: u64 = 2 * 1024 * 1024;
pub const MAX_PNG: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconRef {
    pub folder: PathBuf,
    pub name: String,
    pub layout: String, // "set" or "plain"
}

impl IconRef {
    pub fn source_path(&self) -> PathBuf {
        self.folder.join(&self.name)
    }

    /// Returns `(kind, size_opt, path)` for all files belonging to this icon.
    pub fn files(&self) -> Vec<(String, Option<u32>, PathBuf)> {
        let mut out = Vec::new();
        if self.layout == "set" {
            for &sub in SET_SUBS {
                let d = self.folder.join(sub);
                let Ok(rd) = fs::read_dir(&d) else {
                    continue;
                };
                let mut names: Vec<String> = rd
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                names.sort();
                for f in names {
                    let p = d.join(&f);
                    if p.is_file() {
                        if let Some((ext, sz)) = parse_form(&f, &self.name) {
                            let kind = if ext == "svg" {
                                sub.to_string()
                            } else {
                                "png".to_string()
                            };
                            out.push((kind, sz, p));
                        }
                    }
                }
            }
        } else if let Ok(rd) = fs::read_dir(&self.folder) {
            let mut names: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            names.sort();
            for f in names {
                let p = self.folder.join(&f);
                if p.is_file() {
                    if let Some((ext, sz)) = parse_form(&f, &self.name) {
                        out.push((ext.to_string(), sz, p));
                    }
                }
            }
        }
        out
    }
}

fn split_sized(base: &str) -> Option<(&str, u32)> {
    let idx = base.rfind(['_', '-'])?;
    let suffix = &base[idx + 1..];
    if suffix.is_empty() || suffix.len() > 4 || !suffix.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let sz: u32 = suffix.parse().ok()?;
    Some((&base[..idx], sz))
}

fn parse_form(fname: &str, name: &str) -> Option<(&'static str, Option<u32>)> {
    let (base, ext_raw) = fname.rsplit_once('.')?;
    let ext = match ext_raw.to_ascii_lowercase().as_str() {
        "svg" => "svg",
        "png" => "png",
        _ => return None,
    };
    if base == name {
        return Some((ext, None));
    }
    if ext == "png" {
        if let Some((stem, sz)) = split_sized(base) {
            if stem == name {
                return Some(("png", Some(sz)));
            }
        }
    }
    None
}

pub fn locate(path: &Path) -> IconRef {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(path)
    };
    let folder = abs.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let fname = abs
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let (base, ext) = fname.rsplit_once('.').unwrap_or((&fname, ""));
    let name = if ext.eq_ignore_ascii_case("png") {
        split_sized(base).map(|(s, _)| s).unwrap_or(base)
    } else {
        base
    }
    .to_string();

    let dir_name = folder.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if SET_SUBS.contains(&dir_name) {
        IconRef {
            folder: folder.parent().unwrap_or(&folder).to_path_buf(),
            name,
            layout: "set".to_string(),
        }
    } else {
        IconRef {
            folder,
            name,
            layout: "plain".to_string(),
        }
    }
}

pub fn icons_in(folder: &Path) -> Vec<IconRef> {
    let abs = if folder.is_absolute() {
        folder.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(folder)
    };
    let is_set = SET_SUBS.iter().any(|s| abs.join(s).is_dir());
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if is_set {
        for &sub in SET_SUBS {
            let d = abs.join(sub);
            let Ok(rd) = fs::read_dir(&d) else {
                continue;
            };
            let mut names: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            names.sort();
            for f in names {
                let ext = f
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if ext == "svg" || ext == "png" {
                    let ic = locate(&d.join(&f));
                    if seen.insert(ic.name.clone()) {
                        out.push(IconRef {
                            folder: abs.clone(),
                            name: ic.name,
                            layout: "set".to_string(),
                        });
                    }
                }
            }
        }
    } else if let Ok(rd) = fs::read_dir(&abs) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for f in names {
            let p = abs.join(&f);
            let ext = f
                .rsplit_once('.')
                .map(|(_, e)| e.to_ascii_lowercase())
                .unwrap_or_default();
            if (ext == "svg" || ext == "png") && p.is_file() {
                let ic = locate(&p);
                if seen.insert(ic.name.clone()) {
                    out.push(ic);
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

#[derive(Debug, Clone, Default)]
pub struct FileFacts {
    pub kind: String,
    pub ok: bool,
    pub why: String,
    pub width: u32,
    pub height: u32,
    pub square: Option<bool>,
    pub viewbox: bool,
    pub current_colour: bool,
    pub raster: bool,
    pub script: bool,
    pub alpha: bool,
    pub opaque_corners: u32,
    pub empty: bool,
    pub margin: Option<f64>,
    pub one_colour: Option<bool>,
}

fn pixel_facts(pix: &IconPixmap) -> FileFacts {
    let w = pix.w as usize;
    let h = pix.h as usize;
    let mut out = FileFacts {
        width: pix.w,
        height: pix.h,
        ..Default::default()
    };
    if w == 0 || h == 0 || pix.rgba.len() < w * h * 4 {
        out.empty = true;
        return out;
    }
    let alpha_at = |x: usize, y: usize| -> u8 { pix.rgba[(y * w + x) * 4 + 3] };

    let mut has_alpha = false;
    let mut top: Option<usize> = None;
    let mut bottom: usize = 0;
    let mut left: usize = w;
    let mut right: usize = 0;

    for y in 0..h {
        let mut row_max = 0u8;
        for x in 0..w {
            let a = alpha_at(x, y);
            if a < 250 {
                has_alpha = true;
            }
            if a > row_max {
                row_max = a;
            }
            if a > 16 {
                if x < left {
                    left = x;
                }
                if x > right {
                    right = x;
                }
            }
        }
        if row_max > 16 {
            if top.is_none() {
                top = Some(y);
            }
            bottom = y;
        }
    }

    out.alpha = has_alpha;
    let corners = [
        alpha_at(0, 0),
        alpha_at(w - 1, 0),
        alpha_at(0, h - 1),
        alpha_at(w - 1, h - 1),
    ];
    out.opaque_corners = corners.iter().filter(|&&c| c > 200).count() as u32;

    let Some(t) = top else {
        out.empty = true;
        return out;
    };
    out.empty = false;
    let min_edge = left.min(t).min(w - 1 - right).min(h - 1 - bottom);
    out.margin = Some(min_edge as f64 / w.max(h) as f64);

    // One-colour heuristic (sampled at stride <= 64)
    let step_x = (w / 64).max(1);
    let step_y = (h / 64).max(1);
    let mut samples: Vec<(i32, i32, i32)> = Vec::new();
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let off = (y * w + x) * 4;
            if pix.rgba[off + 3] > 160 {
                samples.push((
                    pix.rgba[off] as i32,
                    pix.rgba[off + 1] as i32,
                    pix.rgba[off + 2] as i32,
                ));
            }
            x += step_x;
        }
        y += step_y;
    }
    if !samples.is_empty() {
        let n = samples.len() as f64;
        let mr = samples.iter().map(|c| c.0 as f64).sum::<f64>() / n;
        let mg = samples.iter().map(|c| c.1 as f64).sum::<f64>() / n;
        let mb = samples.iter().map(|c| c.2 as f64).sum::<f64>() / n;
        let far = samples
            .iter()
            .filter(|c| {
                let dr = (c.0 as f64 - mr).abs();
                let dg = (c.1 as f64 - mg).abs();
                let db = (c.2 as f64 - mb).abs();
                dr.max(dg).max(db) > 48.0
            })
            .count();
        out.one_colour = Some((far as f64) <= 0.03 * n);
    }
    out
}

fn svg_facts(path: &Path) -> FileFacts {
    let mut out = FileFacts {
        kind: "svg".into(),
        ..Default::default()
    };
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            out.why = format!("cannot be read ({e})");
            return out;
        }
    };
    if meta.len() > MAX_SVG {
        out.why = "the SVG file is larger than 2 MB".to_string();
        return out;
    }
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            out.why = format!("cannot be read ({e})");
            return out;
        }
    };
    if data.windows(8).any(|w| w == b"<!ENTITY") {
        out.why = "the SVG declares entities (not accepted)".to_string();
        return out;
    }
    let text = String::from_utf8_lossy(&data);
    let lower = text.to_ascii_lowercase();
    if !lower.contains("<svg") {
        out.why = "not an SVG picture".to_string();
        return out;
    }
    out.ok = true;
    out.current_colour = text.contains("currentColor");
    if lower.contains("<script") || has_event_handler_attr(&lower) {
        out.script = true;
    }
    if lower.contains("<image") {
        out.raster = true;
    }
    // Extract viewBox or width/height from opening <svg ...> tag
    if let Some(svg_open) = extract_svg_open_tag(&text) {
        let mut wh: Option<(f64, f64)> = None;
        if let Some(vb) = extract_attr(svg_open, "viewBox") {
            let nums: Vec<f64> = vb
                .replace(',', " ")
                .split_whitespace()
                .filter_map(|t| t.parse::<f64>().ok())
                .collect();
            if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                out.viewbox = true;
                wh = Some((nums[2], nums[3]));
            }
        }
        if wh.is_none() {
            if let (Some(ws), Some(hs)) = (
                extract_attr(svg_open, "width"),
                extract_attr(svg_open, "height"),
            ) {
                let parse_len = |s: &str| -> Option<f64> {
                    let trimmed = s.trim().trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
                    trimmed.parse::<f64>().ok()
                };
                if let (Some(w), Some(h)) = (parse_len(&ws), parse_len(&hs)) {
                    if w > 0.0 && h > 0.0 {
                        wh = Some((w, h));
                    }
                }
            }
        }
        if let Some((w, h)) = wh {
            out.square = Some((w - h).abs() <= 0.01 * w.max(h));
        }
    }
    out
}

fn extract_svg_open_tag(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("<svg")?;
    let end = text[start..].find('>')?;
    Some(&text[start..start + end + 1])
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower_tag = tag.to_ascii_lowercase();
    let needle = format!("{}=", name.to_ascii_lowercase());
    let idx = lower_tag.find(&needle)?;
    let rest = tag[idx + needle.len()..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

fn has_event_handler_attr(lower: &str) -> bool {
    // Detect HTML/SVG event handler attributes like ` onclick=`, ` onload=`
    let bytes = lower.as_bytes();
    for i in 0..bytes.len().saturating_sub(4) {
        if bytes[i].is_ascii_whitespace() && bytes[i + 1] == b'o' && bytes[i + 2] == b'n' {
            let mut j = i + 3;
            while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > i + 3 && j < bytes.len() && bytes[j] == b'=' {
                return true;
            }
        }
    }
    false
}

/// Inspect one SVG or PNG file.
pub fn inspect(path: &Path) -> FileFacts {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "svg" {
        let mut f = svg_facts(path);
        if f.ok && !f.script {
            match icon_loader::decode_icon_file(path, 64) {
                Some(pix) => {
                    let px = pixel_facts(&pix);
                    f.empty = px.empty;
                    f.margin = px.margin;
                    f.one_colour = px.one_colour;
                    f.opaque_corners = px.opaque_corners;
                }
                None => {
                    f.ok = false;
                    f.why = "the SVG draws nothing that can be read".to_string();
                }
            }
        }
        return f;
    }
    if ext == "png" {
        let mut out = FileFacts {
            kind: "png".into(),
            ..Default::default()
        };
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => {
                out.why = format!("cannot be read ({e})");
                return out;
            }
        };
        if meta.len() > MAX_PNG {
            out.why = "the PNG file is larger than 16 MB".to_string();
            return out;
        }
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                out.why = format!("cannot be read ({e})");
                return out;
            }
        };
        // Read native PNG dimensions from IHDR (bytes 16..24) before decode
        let native_wh = if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
            let nw = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let nh = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some((nw, nh))
        } else {
            None
        };
        let target = native_wh
            .map(|(w, h)| w.max(h).clamp(8, 512))
            .unwrap_or(64);
        let Some(pix) = icon_loader::decode_png_bytes(&bytes, target) else {
            out.why = "not a PNG picture that can be read".to_string();
            return out;
        };
        let mut pf = pixel_facts(&pix);
        if let Some((nw, nh)) = native_wh {
            pf.width = nw;
            pf.height = nh;
        }
        pf.kind = "png".into();
        pf.ok = true;
        pf.square = Some(pf.width == pf.height);
        return pf;
    }
    FileFacts {
        kind: ext.clone(),
        ok: false,
        why: format!(
            "only SVG and PNG pictures are used (this is .{})",
            if ext.is_empty() { "?" } else { &ext }
        ),
        ..Default::default()
    }
}

pub fn device_sizes(sizes: &[u32]) -> Vec<u32> {
    let mut set = BTreeSet::new();
    for &z in sizes {
        set.insert(z);
        set.insert(z * 2);
    }
    set.into_iter().collect()
}

pub fn check(icon: &IconRef, sizes: &[u32], tint: bool) -> Vec<(String, String)> {
    let files = icon.files();
    let mut msgs: Vec<(String, String)> = Vec::new();
    if files.is_empty() {
        return vec![(
            "error".into(),
            format!("No SVG or PNG picture named '{}' was found there.", icon.name),
        )];
    }
    let need = device_sizes(sizes);
    let svgs: Vec<PathBuf> = files
        .iter()
        .filter(|(k, _, _)| k == "svg" || k == "svg-tintable")
        .map(|(_, _, p)| p.clone())
        .collect();
    let mut pngs: Vec<(Option<u32>, PathBuf)> = files
        .iter()
        .filter(|(k, _, _)| k == "png")
        .map(|(_, z, p)| (*z, p.clone()))
        .collect();
    pngs.sort_by_key(|(z, _)| z.unwrap_or(0));

    let mut facts: HashMap<PathBuf, FileFacts> = HashMap::new();
    for (_, _, p) in &files {
        facts.insert(p.clone(), inspect(p));
    }

    for (_, _, p) in &files {
        let f = &facts[p];
        let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !f.ok {
            msgs.push(("error".into(), format!("{base}: {}.", f.why)));
        }
    }
    for (_, _, p) in &files {
        let f = &facts[p];
        if !f.ok {
            continue;
        }
        let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if f.script {
            msgs.push((
                "error".into(),
                format!("{base} contains a script or event handler: not accepted."),
            ));
        }
        if f.empty {
            msgs.push((
                "error".into(),
                format!("{base} is fully transparent: it would draw nothing."),
            ));
        }
    }

    let any_usable = facts.values().any(|f| f.ok && !f.empty && !f.script);
    if msgs.iter().any(|(l, _)| l == "error") && !any_usable {
        return msgs;
    }

    let good_svg: Vec<&PathBuf> = svgs
        .iter()
        .filter(|p| facts.get(*p).map(|f| f.ok && !f.script && !f.empty).unwrap_or(false))
        .collect();
    let good_png: Vec<(Option<u32>, &PathBuf)> = pngs
        .iter()
        .filter(|(_, p)| facts.get(p).map(|f| f.ok && !f.empty).unwrap_or(false))
        .map(|(z, p)| (*z, p))
        .collect();

    let need_str = need
        .iter()
        .map(|z| z.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    if let Some(first_svg) = good_svg.first() {
        msgs.push((
            "ok".into(),
            format!("SVG: sharp at every size ({need_str} px)."),
        ));
        let f = &facts[*first_svg];
        if !f.viewbox {
            msgs.push((
                "warn".into(),
                "The SVG has no viewBox: some sizes may be cut or shifted.".into(),
            ));
        }
        if f.raster {
            msgs.push((
                "warn".into(),
                "The SVG holds a bitmap inside: it gets blurry when drawn large.".into(),
            ));
        }
    } else if !good_png.is_empty() {
        let mut have: BTreeSet<u32> = BTreeSet::new();
        let mut biggest = 0u32;
        for (_, p) in &good_png {
            let w = facts[*p].width;
            have.insert(w);
            if w > biggest {
                biggest = w;
            }
        }
        let max_need = need.iter().copied().max().unwrap_or(16);
        let missing: Vec<String> = need
            .iter()
            .filter(|z| !have.contains(z))
            .map(|z| z.to_string())
            .collect();
        if biggest < max_need {
            msgs.push((
                "warn".into(),
                format!(
                    "The largest PNG is {biggest} px but this place draws up to {max_need} px (200 % scale): it gets blurry. Add an SVG or a PNG of at least {max_need} px."
                ),
            ));
        }
        if !missing.is_empty() {
            msgs.push((
                "warn".into(),
                format!(
                    "No PNG made for {} px: those sizes are scaled from another size (small icons look sharpest when drawn for their size).",
                    missing.join(", ")
                ),
            ));
        } else {
            msgs.push((
                "ok".into(),
                format!("A PNG for every size drawn ({need_str} px)."),
            ));
        }
    }

    let first_path = good_svg
        .first()
        .copied()
        .or_else(|| good_png.last().map(|(_, p)| *p));
    if let Some(fp) = first_path {
        let first = &facts[fp];
        if first.square == Some(false) {
            msgs.push((
                "warn".into(),
                "The picture is not square: it is drawn fitted into a square, with empty bands."
                    .into(),
            ));
        }
        for (_, p) in &good_png {
            let pf = &facts[*p];
            if pf.width != pf.height {
                let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                msgs.push((
                    "warn".into(),
                    format!("{base} is not square ({} x {}).", pf.width, pf.height),
                ));
                break;
            }
        }
        if first.opaque_corners >= 3 || (first.kind == "png" && !first.alpha) {
            msgs.push((
                "warn".into(),
                "The background is not transparent: it shows as a box on light and dark.".into(),
            ));
        }
        if let Some(mg) = first.margin {
            if mg <= 0.0 {
                msgs.push((
                    "warn".into(),
                    "The drawing touches the edge: it looks bigger than the icons next to it (leave about 1 px at 16 px, about 6 %)."
                        .into(),
                ));
            } else if mg > 0.25 {
                msgs.push((
                    "warn".into(),
                    format!(
                        "Much empty edge ({} %): it looks small next to other icons.",
                        (mg * 100.0).round() as i32
                    ),
                ));
            } else {
                msgs.push((
                    "ok".into(),
                    format!(
                        "Margin {} % (about 6 % is the house size).",
                        (mg * 100.0).round() as i32
                    ),
                ));
            }
        }
        if tint && first.one_colour == Some(false) {
            msgs.push((
                "warn".into(),
                "This place recolours its icon to the text colour, so a colour picture turns into a one-colour shape. Untick \"Recolour\" to keep its colours."
                    .into(),
            ));
        } else if tint && first.one_colour == Some(true) {
            msgs.push((
                "ok".into(),
                "One colour: it is recoloured to match light and dark.".into(),
            ));
        }
        if !tint && !good_svg.is_empty() && facts[good_svg[0]].current_colour {
            msgs.push((
                "warn".into(),
                "The SVG uses currentColor but this place does not recolour: it draws black. Tick \"Recolour\" or give it fixed colours."
                    .into(),
            ));
        }
    }
    msgs
}

pub fn worst(msgs: &[(String, String)]) -> &'static str {
    if msgs.iter().any(|(l, _)| l == "error") {
        "error"
    } else if msgs.iter().any(|(l, _)| l == "warn") {
        "warn"
    } else {
        "ok"
    }
}

pub fn store_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, SHORT)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join(SHORT))
        .join("icons")
}

pub fn stable_roots() -> Vec<PathBuf> {
    let temp: HashSet<PathBuf> = env::var("NFUA_ASSETS_DIR")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    assets::source_roots()
        .into_iter()
        .filter(|r| !temp.contains(r))
        .collect()
}

pub fn is_under(path: &Path, root: &Path) -> bool {
    let Ok(rp) = fs::canonicalize(path) else {
        return false;
    };
    let Ok(rr) = fs::canonicalize(root) else {
        return false;
    };
    rp == rr || rp.starts_with(&rr)
}

pub fn safe_slug(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Adopt `icon` for `slot_id`: keep in place if already in studio store or stable roots,
/// else copy all its forms into `~/.local/share/nfua/studio/icons/<slot>/<stamp>/`.
pub fn adopt(icon: &IconRef, slot_id: &str) -> Result<(String, Vec<PathBuf>), String> {
    let store = store_dir();
    if store.is_dir() && is_under(&icon.folder, &store) {
        return Ok((icon.source_path().to_string_lossy().to_string(), Vec::new()));
    }
    for root in stable_roots() {
        if root.is_dir() && is_under(&icon.folder, &root) {
            if let (Ok(rp), Ok(rr)) = (
                fs::canonicalize(&icon.folder),
                fs::canonicalize(&root),
            ) {
                if let Ok(rel_dir) = rp.strip_prefix(&rr) {
                    let rel = rel_dir.join(&icon.name);
                    return Ok((rel.to_string_lossy().to_string(), Vec::new()));
                }
            }
        }
    }
    let safe = safe_slug(slot_id);
    let stamp = format_timestamp_now();
    let mut dest = store.join(&safe).join(&stamp);
    let mut n = 1u32;
    while dest.exists() {
        n += 1;
        dest = store.join(&safe).join(format!("{stamp}-{n}"));
    }
    let mut copied = Vec::new();
    for (kind, _, p) in icon.files() {
        let sub = if icon.layout == "set" {
            if kind == "png" {
                p.parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                kind
            }
        } else {
            String::new()
        };
        let fname = p.file_name().unwrap_or_default();
        let target = if sub.is_empty() {
            dest.join(fname)
        } else {
            dest.join(sub).join(fname)
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create store folder: {e}"))?;
        }
        fs::copy(&p, &target).map_err(|e| format!("cannot copy icon file: {e}"))?;
        copied.push(target);
    }
    Ok((dest.join(&icon.name).to_string_lossy().to_string(), copied))
}
