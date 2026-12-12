//! Zero-dependency pure-Rust Markdown parser and split-pane `ShmSurface` renderer
//! supporting headings, bold/italic/code spans, links, bullet/ordered lists,
//! blockquotes, syntax-highlighted fenced code blocks, and dividers.

use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, stroke_rounded_rect};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::syntax::{
    detect_palette_kind, token_color_for_bg, tokenize_line_into, SyntaxLang, TokenKind,
    TokenSpan,
};
use crate::ui::{Palette, Rect, PT_TO_PX};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdSpan {
    Text(String),
    Bold(String),
    Italic(String),
    BoldItalic(String),
    Code(String),
    Link { label: String, url: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdBlock {
    Heading {
        level: u8,
        spans: Vec<MdSpan>,
    },
    Paragraph {
        spans: Vec<MdSpan>,
    },
    ListItem {
        indent: usize,
        bullet: Option<String>, // None = unordered dot; Some("1.") = ordered
        spans: Vec<MdSpan>,
    },
    Blockquote {
        spans: Vec<MdSpan>,
    },
    CodeBlock {
        lang: String,
        lines: Vec<String>,
    },
    Divider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanStyle {
    Normal,
    Bold,
    Italic,
    BoldItalic,
    Code,
    Link,
}

impl SpanStyle {
    fn font_role(self) -> FontRole {
        match self {
            Self::Bold | Self::BoldItalic => FontRole::UiBold,
            Self::Code => FontRole::Mono,
            Self::Normal | Self::Italic | Self::Link => FontRole::UiRegular,
        }
    }
}

/// Parse inline Markdown spans: `` `code` ``, `***bold italic***`, `**bold**`, `__bold__`,
/// `*italic*`, `_italic_`, and `[label](url)`.
pub fn parse_inline_spans(input: &str) -> Vec<MdSpan> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut i = 0usize;

    let flush_plain = |plain: &mut String, out: &mut Vec<MdSpan>| {
        if !plain.is_empty() {
            out.push(MdSpan::Text(std::mem::take(plain)));
        }
    };

    while i < n {
        let ch = chars[i];
        // Backslash escape for Markdown punctuation
        if ch == '\\' && i + 1 < n && matches!(chars[i + 1], '\\' | '`' | '*' | '_' | '[' | ']' | '#' | '-') {
            plain.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // Inline code span `...`
        if ch == '`' {
            let mut end = i + 1;
            while end < n && chars[end] != '`' {
                end += 1;
            }
            if end < n {
                flush_plain(&mut plain, &mut out);
                let code: String = chars[i + 1..end].iter().collect();
                out.push(MdSpan::Code(code));
                i = end + 1;
                continue;
            }
        }
        // Bold+Italic ***...***
        if (ch == '*' || ch == '_')
            && i + 2 < n
            && chars[i + 1] == ch
            && chars[i + 2] == ch
        {
            let mut end = i + 3;
            while end + 2 < n
                && !(chars[end] == ch && chars[end + 1] == ch && chars[end + 2] == ch)
            {
                end += 1;
            }
            if end + 2 < n && end > i + 3 {
                flush_plain(&mut plain, &mut out);
                let s: String = chars[i + 3..end].iter().collect();
                out.push(MdSpan::BoldItalic(s));
                i = end + 3;
                continue;
            }
        }
        // Bold **...** or __...__
        if (ch == '*' || ch == '_') && i + 1 < n && chars[i + 1] == ch {
            let mut end = i + 2;
            while end + 1 < n && !(chars[end] == ch && chars[end + 1] == ch) {
                end += 1;
            }
            if end + 1 < n && end > i + 2 {
                flush_plain(&mut plain, &mut out);
                let s: String = chars[i + 2..end].iter().collect();
                out.push(MdSpan::Bold(s));
                i = end + 2;
                continue;
            }
        }
        // Italic *...* or _..._ (require word boundary before `_` so `snake_case` stays plain!)
        if ch == '*'
            || (ch == '_'
                && (i == 0 || chars[i - 1].is_whitespace() || chars[i - 1] == '('))
        {
            let mut end = i + 1;
            while end < n && chars[end] != ch {
                end += 1;
            }
            let valid_close = end < n
                && end > i + 1
                && (ch == '*'
                    || end + 1 == n
                    || !chars[end + 1].is_alphanumeric());
            if valid_close {
                flush_plain(&mut plain, &mut out);
                let s: String = chars[i + 1..end].iter().collect();
                out.push(MdSpan::Italic(s));
                i = end + 1;
                continue;
            }
        }
        // Link [label](url)
        if ch == '[' {
            let mut cb = i + 1;
            while cb < n && chars[cb] != ']' {
                cb += 1;
            }
            if cb + 1 < n && chars[cb + 1] == '(' {
                let mut cp = cb + 2;
                while cp < n && chars[cp] != ')' {
                    cp += 1;
                }
                if cp < n {
                    flush_plain(&mut plain, &mut out);
                    let label: String = chars[i + 1..cb].iter().collect();
                    let url: String = chars[cb + 2..cp].iter().collect();
                    out.push(MdSpan::Link { label, url });
                    i = cp + 1;
                    continue;
                }
            }
        }
        plain.push(ch);
        i += 1;
    }
    flush_plain(&mut plain, &mut out);
    out
}

fn is_horizontal_divider(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    for marker in ['-', '*', '_'] {
        let mut count = 0usize;
        let mut ok = true;
        for ch in trimmed.chars() {
            if ch == marker {
                count += 1;
            } else if ch != ' ' && ch != '\t' {
                ok = false;
                break;
            }
        }
        if ok && count >= 3 {
            return true;
        }
    }
    false
}

fn parse_atx_heading(trimmed: &str) -> Option<(u8, &str)> {
    let level = trimmed.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some((level as u8, rest.trim()))
    } else {
        None
    }
}

fn parse_list_item(line: &str) -> Option<(usize, Option<String>, &str)> {
    let indent_spaces = line.chars().take_while(|&c| c == ' ' || c == '\t').count();
    let indent = indent_spaces / 2;
    let rest = &line[line.char_indices().nth(indent_spaces).map_or(line.len(), |(b, _)| b)..];
    if let Some(after) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
    {
        return Some((indent, None, after.trim_start()));
    }
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0 && digits_len <= 4 {
        let after_digits = &rest[digits_len..];
        if let Some(after) = after_digits.strip_prefix(". ").or_else(|| after_digits.strip_prefix(") ")) {
            let label = format!("{}.", &rest[..digits_len]);
            return Some((indent, Some(label), after.trim_start()));
        }
    }
    None
}

/// Parse Markdown lines into structured blocks.
pub fn parse_markdown(lines: &[String]) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut para_buf = String::new();
    let mut i = 0usize;

    let flush_para = |para_buf: &mut String, blocks: &mut Vec<MdBlock>| {
        let trimmed = para_buf.trim();
        if !trimmed.is_empty() {
            blocks.push(MdBlock::Paragraph {
                spans: parse_inline_spans(trimmed),
            });
        }
        para_buf.clear();
    };

    while i < lines.len() {
        let raw = &lines[i];
        let trimmed = raw.trim();

        // Fenced code block ``` or ~~~
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush_para(&mut para_buf, &mut blocks);
            let fence = if trimmed.starts_with("```") { "```" } else { "~~~" };
            let lang = trimmed[3..].trim().to_string();
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() {
                if lines[i].trim().starts_with(fence) {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i].clone());
                i += 1;
            }
            blocks.push(MdBlock::CodeBlock {
                lang,
                lines: code_lines,
            });
            continue;
        }

        if trimmed.is_empty() {
            flush_para(&mut para_buf, &mut blocks);
            i += 1;
            continue;
        }

        if let Some((level, text)) = parse_atx_heading(trimmed) {
            flush_para(&mut para_buf, &mut blocks);
            blocks.push(MdBlock::Heading {
                level,
                spans: parse_inline_spans(text),
            });
            i += 1;
            continue;
        }

        if is_horizontal_divider(trimmed) {
            flush_para(&mut para_buf, &mut blocks);
            blocks.push(MdBlock::Divider);
            i += 1;
            continue;
        }

        if let Some((indent, bullet, body)) = parse_list_item(raw) {
            flush_para(&mut para_buf, &mut blocks);
            blocks.push(MdBlock::ListItem {
                indent,
                bullet,
                spans: parse_inline_spans(body),
            });
            i += 1;
            continue;
        }

        if let Some(q) = trimmed.strip_prefix('>') {
            flush_para(&mut para_buf, &mut blocks);
            let mut q_text = q.trim_start().to_string();
            while i + 1 < lines.len() {
                let next_tr = lines[i + 1].trim();
                if let Some(nq) = next_tr.strip_prefix('>') {
                    if !q_text.is_empty() {
                        q_text.push(' ');
                    }
                    q_text.push_str(nq.trim_start());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::Blockquote {
                spans: parse_inline_spans(&q_text),
            });
            i += 1;
            continue;
        }

        if !para_buf.is_empty() {
            para_buf.push(' ');
        }
        para_buf.push_str(trimmed);
        i += 1;
    }

    flush_para(&mut para_buf, &mut blocks);
    blocks
}

#[derive(Debug, Clone)]
struct InlineAtom {
    text: String,
    style: SpanStyle,
}

#[derive(Debug, Clone)]
struct WrappedRun {
    text: String,
    style: SpanStyle,
    w: i32,
}

#[derive(Debug, Clone)]
struct WrappedLine {
    runs: Vec<WrappedRun>,
}

fn spans_to_atoms(spans: &[MdSpan]) -> Vec<InlineAtom> {
    let mut atoms = Vec::new();
    for sp in spans {
        let (txt, style) = match sp {
            MdSpan::Text(t) => (t.as_str(), SpanStyle::Normal),
            MdSpan::Bold(t) => (t.as_str(), SpanStyle::Bold),
            MdSpan::Italic(t) => (t.as_str(), SpanStyle::Italic),
            MdSpan::BoldItalic(t) => (t.as_str(), SpanStyle::BoldItalic),
            MdSpan::Code(t) => {
                atoms.push(InlineAtom {
                    text: t.clone(),
                    style: SpanStyle::Code,
                });
                continue;
            }
            MdSpan::Link { label, .. } => (label.as_str(), SpanStyle::Link),
        };
        let mut cur = String::new();
        let mut cur_ws: Option<bool> = None;
        for ch in txt.chars() {
            let ws = ch.is_whitespace();
            if cur_ws == Some(ws) || cur_ws.is_none() {
                cur.push(ch);
                cur_ws = Some(ws);
            } else {
                atoms.push(InlineAtom {
                    text: std::mem::take(&mut cur),
                    style,
                });
                cur.push(ch);
                cur_ws = Some(ws);
            }
        }
        if !cur.is_empty() {
            atoms.push(InlineAtom { text: cur, style });
        }
    }
    atoms
}

fn wrap_inline_atoms(
    text: &mut TextEngine,
    spans: &[MdSpan],
    lpx: f32,
    scale: f32,
    max_w: i32,
    code_pad_x: i32,
) -> Vec<WrappedLine> {
    let atoms = spans_to_atoms(spans);
    let max_w = max_w.max(32);
    let mut lines = Vec::new();
    let mut cur_runs: Vec<WrappedRun> = Vec::new();
    let mut cur_x = 0i32;

    for atom in atoms {
        let is_ws = atom.style != SpanStyle::Code && atom.text.chars().all(char::is_whitespace);
        if cur_runs.is_empty() && is_ws {
            continue;
        }
        let raw_w = text.measure_width(&atom.text, lpx, scale, atom.style.font_role());
        let pad = if atom.style == SpanStyle::Code {
            code_pad_x * 2
        } else {
            0
        };
        let w = raw_w + pad;
        if !cur_runs.is_empty() && cur_x + w > max_w && !is_ws {
            while cur_runs
                .last()
                .is_some_and(|r| r.style != SpanStyle::Code && r.text.chars().all(char::is_whitespace))
            {
                cur_runs.pop();
            }
            lines.push(WrappedLine {
                runs: std::mem::take(&mut cur_runs),
            });
            cur_x = 0;
        }
        // Coalesce adjacent runs of the exact same non-Code style on the same line
        if atom.style != SpanStyle::Code {
            if let Some(last) = cur_runs.last_mut() {
                if last.style == atom.style {
                    last.text.push_str(&atom.text);
                    last.w = text.measure_width(&last.text, lpx, scale, atom.style.font_role());
                    cur_x = cur_runs.iter().map(|r| r.w).sum();
                    continue;
                }
            }
        }
        cur_runs.push(WrappedRun {
            text: atom.text,
            style: atom.style,
            w,
        });
        cur_x += w;
    }

    while cur_runs
        .last()
        .is_some_and(|r| r.style != SpanStyle::Code && r.text.chars().all(char::is_whitespace))
    {
        cur_runs.pop();
    }
    if !cur_runs.is_empty() || lines.is_empty() {
        lines.push(WrappedLine { runs: cur_runs });
    }
    lines
}

fn syntax_lang_from_fence(tag: &str) -> SyntaxLang {
    let low = tag.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    match low.as_str() {
        "rs" | "rust" => SyntaxLang::Rust,
        "py" | "python" | "python3" => SyntaxLang::Python,
        "json" | "jsonc" => SyntaxLang::Json,
        "toml" | "ini" => SyntaxLang::Toml,
        "sh" | "bash" | "zsh" | "shell" => SyntaxLang::Shell,
        "c" => SyntaxLang::C,
        "cpp" | "c++" | "cxx" | "hpp" => SyntaxLang::Cpp,
        "js" | "javascript" | "jsx" => SyntaxLang::JavaScript,
        "ts" | "typescript" | "tsx" => SyntaxLang::TypeScript,
        "html" | "xml" | "svg" => SyntaxLang::Html,
        "css" | "scss" => SyntaxLang::Css,
        "md" | "markdown" => SyntaxLang::Markdown,
        _ => SyntaxLang::PlainText,
    }
}

#[derive(Debug, Clone)]
pub struct PreviewMetrics {
    pub max_scroll: i32,
    pub scroll_track: Option<Rect>,
    pub scroll_thumb: Option<Rect>,
}

/// Render Markdown split-pane preview into `surf` inside `pane`, returning scroll/layout metrics.
#[allow(clippy::too_many_arguments)]
pub fn render_markdown_preview(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lines: &[String],
    pane: Rect,
    scroll_px: &mut i32,
    base_pt: f32,
    zoom: i32,
    scale: f32,
    pal: &Palette,
    hover_thumb: bool,
) -> PreviewMetrics {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bdr_px = s(1).max(1);

    let bg = mix_rgb(pal.ed_bg, pal.bar_bg, 0.22);
    let code_bg = mix_rgb(pal.ed_bg, pal.bar_bg, 0.55);
    let code_bdr = pal.guide;
    let syn_pal = detect_palette_kind(code_bg, pal.bar_bg);
    let inline_code_bg = pal.dlg_pill_bg;
    let inline_code_fg = token_color_for_bg(TokenKind::String, syn_pal, inline_code_bg, inline_code_bg);
    let heading_col = token_color_for_bg(TokenKind::Heading, syn_pal, bg, bg);
    let italic_col = token_color_for_bg(TokenKind::Type, syn_pal, bg, bg);
    let link_col = pal.dlg_instr;

    surf.fill_rect(pane.x, pane.y, pane.w, pane.h, bg);

    if pane.w < s(48) || pane.h < s(24) {
        return PreviewMetrics {
            max_scroll: 0,
            scroll_track: None,
            scroll_thumb: None,
        };
    }

    let blocks = parse_markdown(lines);
    let pad_x = s(18).min((pane.w / 8).max(s(4)));
    let pad_y = s(14);
    let sb_w = s(14);
    let body_lpx = (base_pt * (zoom as f32 / 100.0) * PT_TO_PX).clamp(8.0, 40.0);
    let code_lpx = (body_lpx * 0.92).clamp(7.5, 36.0);
    let code_pad_x = s(4);
    let max_content_w = (pane.w - pad_x * 2 - sb_w).max(s(40));

    enum DrawItem {
        Line {
            y: i32,
            x: i32,
            lpx: f32,
            asc: i32,
            lh: i32,
            wrapped: WrappedLine,
            default_col: (u8, u8, u8),
            prefix_bullet: Option<(String, (u8, u8, u8))>,
            underline_y: Option<i32>,
        },
        Rule {
            y: i32,
            x: i32,
            w: i32,
            h: i32,
            col: (u8, u8, u8),
        },
        QuoteBar {
            y: i32,
            x: i32,
            h: i32,
        },
        CodeBox {
            y: i32,
            x: i32,
            w: i32,
            h: i32,
            lang: String,
            lines: Vec<String>,
            asc: i32,
            lh: i32,
        },
    }

    let mut items = Vec::new();
    let mut cur_y = pad_y;
    let (_, _, body_lh_raw) = text.line_metrics(body_lpx, scale, FontRole::UiRegular);
    let body_lh = (body_lh_raw + s(4)).max(s(14));

    for blk in &blocks {
        match blk {
            MdBlock::Heading { level, spans } => {
                let mult = match level {
                    1 => 1.55,
                    2 => 1.32,
                    3 => 1.16,
                    _ => 1.04,
                };
                let hlpx = (body_lpx * mult).clamp(10.0, 56.0);
                let (h_asc, _, h_lh_raw) = text.line_metrics(hlpx, scale, FontRole::UiBold);
                let h_lh = (h_lh_raw + s(4)).max(s(14));
                let wrapped = wrap_inline_atoms(text, spans, hlpx, scale, max_content_w, code_pad_x);
                let h_col = if *level <= 2 { heading_col } else { pal.ed_fg };
                let last_idx = wrapped.len().saturating_sub(1);
                for (li, wl) in wrapped.into_iter().enumerate() {
                    let ul = if *level <= 2 && li == last_idx {
                        Some(cur_y + h_lh + s(3))
                    } else {
                        None
                    };
                    items.push(DrawItem::Line {
                        y: cur_y,
                        x: pane.x + pad_x,
                        lpx: hlpx,
                        asc: h_asc,
                        lh: h_lh,
                        wrapped: wl,
                        default_col: h_col,
                        prefix_bullet: None,
                        underline_y: ul,
                    });
                    cur_y += h_lh;
                }
                if *level <= 2 {
                    cur_y += s(8);
                } else {
                    cur_y += s(4);
                }
            }
            MdBlock::Paragraph { spans } => {
                let (asc, _, _) = text.line_metrics(body_lpx, scale, FontRole::UiRegular);
                let wrapped = wrap_inline_atoms(text, spans, body_lpx, scale, max_content_w, code_pad_x);
                for wl in wrapped {
                    items.push(DrawItem::Line {
                        y: cur_y,
                        x: pane.x + pad_x,
                        lpx: body_lpx,
                        asc,
                        lh: body_lh,
                        wrapped: wl,
                        default_col: pal.ed_fg,
                        prefix_bullet: None,
                        underline_y: None,
                    });
                    cur_y += body_lh;
                }
                cur_y += s(8);
            }
            MdBlock::ListItem { indent, bullet, spans } => {
                let (asc, _, _) = text.line_metrics(body_lpx, scale, FontRole::UiRegular);
                let indent_px = ((*indent).min(6) as i32) * s(16) + s(18);
                let item_x = pane.x + pad_x + indent_px;
                let item_w = (max_content_w - indent_px).max(s(32));
                let wrapped = wrap_inline_atoms(text, spans, body_lpx, scale, item_w, code_pad_x);
                let b_str = bullet.clone().unwrap_or_else(|| "\u{2022}".to_string());
                for (li, wl) in wrapped.into_iter().enumerate() {
                    items.push(DrawItem::Line {
                        y: cur_y,
                        x: item_x,
                        lpx: body_lpx,
                        asc,
                        lh: body_lh,
                        wrapped: wl,
                        default_col: pal.ed_fg,
                        prefix_bullet: if li == 0 {
                            Some((b_str.clone(), pal.accent))
                        } else {
                            None
                        },
                        underline_y: None,
                    });
                    cur_y += body_lh;
                }
                cur_y += s(3);
            }
            MdBlock::Blockquote { spans } => {
                let (asc, _, _) = text.line_metrics(body_lpx, scale, FontRole::UiRegular);
                let qx = pane.x + pad_x + s(14);
                let qw = (max_content_w - s(14)).max(s(32));
                let wrapped = wrap_inline_atoms(text, spans, body_lpx, scale, qw, code_pad_x);
                let y0 = cur_y;
                for wl in wrapped {
                    items.push(DrawItem::Line {
                        y: cur_y,
                        x: qx,
                        lpx: body_lpx,
                        asc,
                        lh: body_lh,
                        wrapped: wl,
                        default_col: pal.dim,
                        prefix_bullet: None,
                        underline_y: None,
                    });
                    cur_y += body_lh;
                }
                items.push(DrawItem::QuoteBar {
                    y: y0 + s(2),
                    x: pane.x + pad_x + s(2),
                    h: (cur_y - y0 - s(4)).max(s(8)),
                });
                cur_y += s(8);
            }
            MdBlock::CodeBlock { lang, lines: clines } => {
                let (c_asc, _, c_lh_raw) = text.line_metrics(code_lpx, scale, FontRole::Mono);
                let c_lh = (c_lh_raw + s(3)).max(s(12));
                let box_pad_y = s(10);
                let header_h = if lang.is_empty() { 0 } else { s(18) };
                let rows = clines.len().max(1) as i32;
                let box_h = box_pad_y * 2 + header_h + rows * c_lh;
                items.push(DrawItem::CodeBox {
                    y: cur_y,
                    x: pane.x + pad_x,
                    w: max_content_w,
                    h: box_h,
                    lang: lang.clone(),
                    lines: clines.clone(),
                    asc: c_asc,
                    lh: c_lh,
                });
                cur_y += box_h + s(10);
            }
            MdBlock::Divider => {
                items.push(DrawItem::Rule {
                    y: cur_y + s(6),
                    x: pane.x + pad_x,
                    w: max_content_w,
                    h: bdr_px,
                    col: pal.dlg_div,
                });
                cur_y += s(14);
            }
        }
    }

    let total_h = (cur_y + pad_y).max(0);
    let max_scroll = (total_h - pane.h).max(0);
    *scroll_px = (*scroll_px).clamp(0, max_scroll);
    let content_clip_r = pane.x + pane.w - if max_scroll > 0 { sb_w } else { 0 };
    let mut tok_buf: Vec<TokenSpan> = Vec::new();

    for item in items {
        match item {
            DrawItem::Rule { y, x, w, h, col } => {
                let sy = pane.y + y - *scroll_px;
                if sy + h >= pane.y && sy < pane.y + pane.h {
                    let cy0 = sy.max(pane.y);
                    let cy1 = (sy + h).min(pane.y + pane.h);
                    if cy1 > cy0 {
                        surf.fill_rect(x, cy0, w.min(content_clip_r - x), cy1 - cy0, col);
                    }
                }
            }
            DrawItem::QuoteBar { y, x, h } => {
                let sy = pane.y + y - *scroll_px;
                let cy0 = sy.max(pane.y);
                let cy1 = (sy + h).min(pane.y + pane.h);
                if cy1 > cy0 {
                    surf.fill_rect(x, cy0, s(3).max(2), cy1 - cy0, pal.accent);
                }
            }
            DrawItem::CodeBox {
                y,
                x,
                w,
                h,
                lang,
                lines: clines,
                asc,
                lh,
            } => {
                let sy = pane.y + y - *scroll_px;
                if sy + h < pane.y || sy >= pane.y + pane.h {
                    continue;
                }
                let cy0 = sy.max(pane.y);
                let cy1 = (sy + h).min(pane.y + pane.h);
                let cw = w.min(content_clip_r - x);
                if cw <= 4 || cy1 <= cy0 {
                    continue;
                }
                let rad = s(6).min(cw / 4).min((cy1 - cy0) / 4);
                if sy >= pane.y && sy + h <= pane.y + pane.h && rad > 0 {
                    fill_rounded_rect(surf, x, sy, cw, h, rad, code_bg);
                    stroke_rounded_rect(surf, x, sy, cw, h, rad, bdr_px, code_bdr);
                } else {
                    surf.fill_rect(x, cy0, cw, cy1 - cy0, code_bg);
                    surf.stroke_rect(x, cy0, cw, cy1 - cy0, bdr_px, code_bdr);
                }

                let mut ly = sy + s(10);
                if !lang.is_empty() {
                    let badge_lpx = (code_lpx * 0.85).clamp(7.0, 24.0);
                    let (b_asc, _, _) = text.line_metrics(badge_lpx, scale, FontRole::UiBold);
                    if ly + b_asc >= pane.y && ly + b_asc < pane.y + pane.h {
                        surf.draw_text(
                            text,
                            x + s(10),
                            ly + b_asc,
                            x + cw - s(8),
                            &lang,
                            badge_lpx,
                            scale,
                            FontRole::UiBold,
                            pal.dim,
                        );
                    }
                    ly += s(18);
                }

                let syn_lang = syntax_lang_from_fence(&lang);
                for cl in &clines {
                    if ly + asc >= pane.y && ly < pane.y + pane.h {
                        let cx0 = x + s(10);
                        let max_cx = x + cw - s(8);
                        if syn_lang != SyntaxLang::PlainText {
                            tokenize_line_into(cl, syn_lang, &mut tok_buf);
                            let chars: Vec<(usize, char)> = cl.char_indices().collect();
                            let n = chars.len();
                            let byte_at = |c: usize| chars.get(c).map_or(cl.len(), |(b, _)| *b);
                            let mut pen_x = cx0;
                            let mut cur_c = 0usize;
                            for sp in &tok_buf {
                                if sp.start > cur_c {
                                    let seg = &cl[byte_at(cur_c)..byte_at(sp.start)];
                                    pen_x += surf.draw_text(
                                        text,
                                        pen_x,
                                        ly + asc,
                                        max_cx,
                                        seg,
                                        code_lpx,
                                        scale,
                                        FontRole::Mono,
                                        pal.ed_fg,
                                    );
                                }
                                let seg = &cl[byte_at(sp.start)..byte_at(sp.end)];
                                let col = token_color_for_bg(sp.kind, syn_pal, code_bg, code_bg);
                                pen_x += surf.draw_text(
                                    text,
                                    pen_x,
                                    ly + asc,
                                    max_cx,
                                    seg,
                                    code_lpx,
                                    scale,
                                    FontRole::Mono,
                                    col,
                                );
                                cur_c = sp.end;
                            }
                            if cur_c < n {
                                let seg = &cl[byte_at(cur_c)..];
                                surf.draw_text(
                                    text,
                                    pen_x,
                                    ly + asc,
                                    max_cx,
                                    seg,
                                    code_lpx,
                                    scale,
                                    FontRole::Mono,
                                    pal.ed_fg,
                                );
                            }
                        } else {
                            surf.draw_text(
                                text,
                                cx0,
                                ly + asc,
                                max_cx,
                                cl,
                                code_lpx,
                                scale,
                                FontRole::Mono,
                                pal.ed_fg,
                            );
                        }
                    }
                    ly += lh;
                }
            }
            DrawItem::Line {
                y,
                x,
                lpx,
                asc,
                lh,
                wrapped,
                default_col,
                prefix_bullet,
                underline_y,
            } => {
                let sy = pane.y + y - *scroll_px;
                if sy + lh < pane.y || sy >= pane.y + pane.h {
                    continue;
                }
                if sy < pane.y || sy + asc > pane.y + pane.h {
                    continue;
                }
                if let Some((b_txt, b_col)) = prefix_bullet {
                    let bx = (x - s(14)).max(pane.x + pad_x);
                    surf.draw_text(
                        text,
                        bx,
                        sy + asc,
                        x - s(2),
                        &b_txt,
                        lpx,
                        scale,
                        FontRole::UiBold,
                        b_col,
                    );
                }
                let mut rx = x;
                let max_rx = content_clip_r - pad_x / 2;
                for run in wrapped.runs {
                    if rx >= max_rx {
                        break;
                    }
                    match run.style {
                        SpanStyle::Code => {
                            let pill_w = run.w.min(max_rx - rx);
                            if pill_w > code_pad_x * 2 {
                                let ph = (lh - s(2)).max(s(10));
                                let py = sy + (lh - ph) / 2;
                                let rad = s(4).min(ph / 2).min(pill_w / 2);
                                fill_rounded_rect(surf, rx, py, pill_w, ph, rad, inline_code_bg);
                                surf.draw_text(
                                    text,
                                    rx + code_pad_x,
                                    sy + asc,
                                    rx + pill_w - code_pad_x / 2,
                                    &run.text,
                                    lpx,
                                    scale,
                                    FontRole::Mono,
                                    inline_code_fg,
                                );
                            }
                            rx += run.w;
                        }
                        SpanStyle::Link => {
                            let drawn = surf.draw_text(
                                text,
                                rx,
                                sy + asc,
                                max_rx,
                                &run.text,
                                lpx,
                                scale,
                                FontRole::UiRegular,
                                link_col,
                            );
                            if drawn > 0 {
                                surf.fill_rect(
                                    rx,
                                    (sy + asc + s(2)).min(pane.y + pane.h - 1),
                                    drawn,
                                    bdr_px,
                                    link_col,
                                );
                            }
                            rx += drawn;
                        }
                        SpanStyle::Italic => {
                            let drawn = surf.draw_text(
                                text,
                                rx,
                                sy + asc,
                                max_rx,
                                &run.text,
                                lpx,
                                scale,
                                FontRole::UiRegular,
                                italic_col,
                            );
                            rx += drawn;
                        }
                        SpanStyle::Bold | SpanStyle::BoldItalic | SpanStyle::Normal => {
                            let drawn = surf.draw_text(
                                text,
                                rx,
                                sy + asc,
                                max_rx,
                                &run.text,
                                lpx,
                                scale,
                                run.style.font_role(),
                                default_col,
                            );
                            rx += drawn;
                        }
                    }
                }
                if let Some(uy) = underline_y {
                    let sy_u = pane.y + uy - *scroll_px;
                    if sy_u >= pane.y && sy_u < pane.y + pane.h {
                        surf.fill_rect(
                            x,
                            sy_u,
                            (content_clip_r - x - pad_x / 2).max(1),
                            bdr_px,
                            pal.dlg_div,
                        );
                    }
                }
            }
        }
    }

    let mut scroll_track = None;
    let mut scroll_thumb = None;
    if max_scroll > 0 {
        let tr = Rect::new(pane.x + pane.w - sb_w, pane.y, sb_w, pane.h);
        surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
        let th = clamp_len(
            ((pane.h as f32 / total_h.max(1) as f32) * tr.h as f32).round() as i32,
            s(24),
            tr.h,
        );
        let avail = (tr.h - th).max(0);
        let ty = tr.y + ((*scroll_px as f32 / max_scroll as f32) * avail as f32).round() as i32;
        let thumb = Rect::new(tr.x + s(2), ty, (sb_w - s(4)).max(4), th);
        let tcol = if hover_thumb { pal.sb_hover } else { pal.sb_thumb };
        surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, tcol);
        scroll_track = Some(tr);
        scroll_thumb = Some(thumb);
    }

    PreviewMetrics {
        max_scroll,
        scroll_track,
        scroll_thumb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_markdown_parser_headings_bold_code_lists_fences_dividers() {
        let src = "\
# Welcome Heading
## Sub Heading

A paragraph with **bold**, *italic*, `inline_code()`, and [link](https://example.org).

- First item with **strong** text
- Second item with `fn main()`
1. Ordered item one

> Quoted note

---

```rust
fn main() { println!(\"hi\"); }
```";
        let lines: Vec<String> = src.lines().map(String::from).collect();
        let blocks = parse_markdown(&lines);
        assert!(matches!(blocks[0], MdBlock::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], MdBlock::Heading { level: 2, .. }));
        assert!(blocks.iter().any(|b| matches!(b, MdBlock::Divider)));
        assert!(blocks.iter().any(|b| matches!(b, MdBlock::Blockquote { .. })));

        let para = blocks
            .iter()
            .find_map(|b| match b {
                MdBlock::Paragraph { spans } => Some(spans),
                _ => None,
            })
            .expect("paragraph");
        assert!(para.contains(&MdSpan::Bold("bold".into())));
        assert!(para.contains(&MdSpan::Italic("italic".into())));
        assert!(para.contains(&MdSpan::Code("inline_code()".into())));
        assert!(para.contains(&MdSpan::Link {
            label: "link".into(),
            url: "https://example.org".into()
        }));

        let list_cnt = blocks
            .iter()
            .filter(|b| matches!(b, MdBlock::ListItem { .. }))
            .count();
        assert_eq!(list_cnt, 3);

        let cb = blocks
            .iter()
            .find_map(|b| match b {
                MdBlock::CodeBlock { lang, lines } => Some((lang, lines)),
                _ => None,
            })
            .expect("code block");
        assert_eq!(cb.0, "rust");
        assert_eq!(cb.1.len(), 1);
    }

    #[test]
    fn test_snake_case_not_treated_as_italic_and_unclosed_fence_safe() {
        let spans = parse_inline_spans("use my_var_name and `code_here` ok");
        assert_eq!(
            spans,
            vec![
                MdSpan::Text("use my_var_name and ".into()),
                MdSpan::Code("code_here".into()),
                MdSpan::Text(" ok".into()),
            ]
        );
        let unclosed = vec!["```py".to_string(), "print(1)".to_string()];
        let blocks = parse_markdown(&unclosed);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(blocks[0], MdBlock::CodeBlock { .. }));
    }

    #[test]
    fn test_markdown_preview_renders_pixels_and_scrolls_cleanly() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut md_lines = vec![
            "# Title".to_string(),
            "Paragraph with **bold** and `let x = 1;`.".to_string(),
            "- Bullet A".to_string(),
            "- Bullet B".to_string(),
            "---".to_string(),
            "```rust".to_string(),
            "fn demo() -> usize { 42 }".to_string(),
            "```".to_string(),
        ];
        for i in 0..30 {
            md_lines.push(format!("- Scroll item {i} with `code_{i}`"));
        }
        let mut surf = ShmSurface::new_offscreen(800, 600);
        let pal = Palette::for_mode(false, (0, 120, 215));
        let mut scroll_px = 0i32;
        let m = render_markdown_preview(
            &mut surf,
            &mut text,
            &md_lines,
            Rect::new(0, 0, 800, 600),
            &mut scroll_px,
            11.0,
            100,
            2.0,
            &pal,
            false,
        );
        assert!(m.max_scroll > 0, "tall document must produce scrollable preview");
        assert!(m.scroll_track.is_some() && m.scroll_thumb.is_some());
        let distinct_pixels: std::collections::HashSet<(u8, u8, u8)> = surf
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| (c[0], c[1], c[2]))
            .collect();
        assert!(
            distinct_pixels.len() >= 8,
            "preview must render rich headings/code/list colors onto canvas, got {} distinct colors",
            distinct_pixels.len()
        );

        // Tiny pane must never panic
        let mut tiny = ShmSurface::new_offscreen(40, 20);
        let mut tiny_scroll = 9999;
        let tm = render_markdown_preview(
            &mut tiny,
            &mut text,
            &md_lines,
            Rect::new(0, 0, 40, 20),
            &mut tiny_scroll,
            11.0,
            100,
            2.0,
            &pal,
            false,
        );
        assert_eq!(tm.max_scroll, 0);
        assert!(tm.scroll_track.is_none());
    }
}
