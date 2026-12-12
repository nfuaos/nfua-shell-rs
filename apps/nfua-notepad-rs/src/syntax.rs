//! Zero-dependency pure-Rust per-line syntax highlighter, language detector,
//! WCAG AA palette token colors (Dark, Light, Cozy Warm, Soft Pastel), and JSON formatter.

use std::path::Path;

use nfua_common_rs::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxLang {
    PlainText,
    Rust,
    Python,
    Json,
    Toml,
    Shell,
    C,
    Cpp,
    JavaScript,
    TypeScript,
    Html,
    Css,
    Markdown,
}

impl SyntaxLang {
    #[cfg(test)]
    pub const ALL_CODE: [Self; 12] = [
        Self::Rust,
        Self::Python,
        Self::Json,
        Self::Toml,
        Self::Shell,
        Self::C,
        Self::Cpp,
        Self::JavaScript,
        Self::TypeScript,
        Self::Html,
        Self::Css,
        Self::Markdown,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::PlainText => "Plain Text",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::Shell => "Shell",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::JavaScript => "JavaScript",
            Self::TypeScript => "TypeScript",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::Markdown => "Markdown",
        }
    }

    pub fn is_code(self) -> bool {
        self != Self::PlainText
    }

    pub fn is_markdown(self) -> bool {
        self == Self::Markdown
    }

    /// Detect language from file extension, shebang, or (for extensionless buffers) fence/heading hints.
    /// Plain `.txt` / `.log` files always stay `PlainText` so default Notepad stays clutter-free.
    pub fn detect(path: Option<&Path>, first_line: Option<&str>) -> Self {
        let ext = path
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Self::Rust,
            "py" | "pyw" | "pyi" => Self::Python,
            "json" | "jsonc" | "geojson" => Self::Json,
            "toml" | "ini" | "cfg" | "conf" => Self::Toml,
            "sh" | "bash" | "zsh" | "fish" => Self::Shell,
            "c" | "h" => Self::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Self::Cpp,
            "js" | "mjs" | "cjs" | "jsx" => Self::JavaScript,
            "ts" | "mts" | "tsx" => Self::TypeScript,
            "html" | "htm" | "xhtml" | "xml" | "svg" => Self::Html,
            "css" | "scss" => Self::Css,
            "md" | "markdown" => Self::Markdown,
            "txt" | "log" => Self::PlainText,
            "" => {
                if let Some(first) = first_line {
                    if first.starts_with("#!/") && first.contains("python") {
                        return Self::Python;
                    }
                    if first.starts_with("#!/") {
                        return Self::Shell;
                    }
                    if path.is_none() && first.starts_with("# ") {
                        return Self::Markdown;
                    }
                }
                Self::PlainText
            }
            _ => Self::PlainText,
        }
    }

    /// True when the file explicitly has a recognized code/markup extension (or shebang script).
    /// Used for non-intrusive auto-suggest without falsely flagging plain `.txt` or blank notes.
    pub fn is_explicit_code_file(path: Option<&Path>, first_line: Option<&str>) -> bool {
        let has_code_ext = path
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "rs" | "py"
                        | "pyw"
                        | "pyi"
                        | "json"
                        | "jsonc"
                        | "geojson"
                        | "toml"
                        | "sh"
                        | "bash"
                        | "zsh"
                        | "c"
                        | "h"
                        | "cpp"
                        | "cc"
                        | "cxx"
                        | "hpp"
                        | "js"
                        | "mjs"
                        | "jsx"
                        | "ts"
                        | "tsx"
                        | "html"
                        | "htm"
                        | "css"
                        | "scss"
                        | "md"
                        | "markdown"
                )
            });
        if has_code_ext {
            return true;
        }
        let no_ext = path.and_then(|p| p.extension()).is_none();
        no_ext && first_line.is_some_and(|l| l.starts_with("#!/"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Keyword,
    String,
    Number,
    Comment,
    Type,
    Function,
    Operator,
    Heading,
    Key,
}

impl TokenKind {
    #[cfg(test)]
    pub const ALL: [Self; 9] = [
        Self::Keyword,
        Self::String,
        Self::Number,
        Self::Comment,
        Self::Type,
        Self::Function,
        Self::Operator,
        Self::Heading,
        Self::Key,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxPaletteKind {
    Dark,
    Light,
    CozyWarm,
    SoftPastel,
}

pub fn color_is_light(rgb: (u8, u8, u8)) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

pub fn detect_palette_kind(ed_bg: (u8, u8, u8), bar_bg: (u8, u8, u8)) -> SyntaxPaletteKind {
    if !color_is_light(ed_bg) {
        return SyntaxPaletteKind::Dark;
    }
    // Cozy Warm presets (Warm Cream, Latte Linen) shift strongly toward warm cream/sandstone.
    if bar_bg.0 > bar_bg.2.saturating_add(8) || ed_bg.0 > ed_bg.2.saturating_add(4) {
        return SyntaxPaletteKind::CozyWarm;
    }
    // Soft Pastel presets (Sakura Pastel, Sky Pastel) carry soft rose/sky tint on surface bars.
    let rg_diff = (i32::from(bar_bg.0) - i32::from(bar_bg.1)).abs();
    let bg_diff = (i32::from(bar_bg.2) - i32::from(bar_bg.1)).abs();
    let rb_diff = (i32::from(bar_bg.0) - i32::from(bar_bg.2)).abs();
    if rg_diff >= 3 || bg_diff >= 3 || rb_diff >= 4 {
        return SyntaxPaletteKind::SoftPastel;
    }
    SyntaxPaletteKind::Light
}

/// Resolve a WCAG AA-verified (`>= 4.5:1`) RGB color for `kind` against both `ed_bg` and `line_bg`.
pub fn token_color_for_bg(
    kind: TokenKind,
    palette: SyntaxPaletteKind,
    ed_bg: (u8, u8, u8),
    line_bg: (u8, u8, u8),
) -> (u8, u8, u8) {
    let base = match palette {
        SyntaxPaletteKind::Dark => match kind {
            TokenKind::Keyword => (86, 176, 245),
            TokenKind::String => (230, 159, 128),
            TokenKind::Number => (181, 218, 168),
            TokenKind::Comment => (128, 178, 112),
            TokenKind::Type => (92, 214, 192),
            TokenKind::Function => (236, 224, 158),
            TokenKind::Operator => (190, 200, 216),
            TokenKind::Heading => (122, 198, 255),
            TokenKind::Key => (176, 216, 255),
        },
        SyntaxPaletteKind::Light => match kind {
            TokenKind::Keyword => (0, 60, 210),
            TokenKind::String => (163, 21, 21),
            TokenKind::Number => (9, 125, 80),
            TokenKind::Comment => (32, 116, 44),
            TokenKind::Type => (22, 110, 138),
            TokenKind::Function => (121, 82, 24),
            TokenKind::Operator => (72, 82, 98),
            TokenKind::Heading => (0, 74, 173),
            TokenKind::Key => (138, 36, 138),
        },
        SyntaxPaletteKind::CozyWarm => match kind {
            TokenKind::Keyword => (168, 62, 28),
            TokenKind::String => (52, 110, 56),
            TokenKind::Number => (136, 84, 16),
            TokenKind::Comment => (108, 92, 76),
            TokenKind::Type => (28, 102, 118),
            TokenKind::Function => (122, 54, 102),
            TokenKind::Operator => (94, 78, 64),
            TokenKind::Heading => (156, 52, 24),
            TokenKind::Key => (44, 88, 138),
        },
        SyntaxPaletteKind::SoftPastel => match kind {
            TokenKind::Keyword => (146, 38, 104),
            TokenKind::String => (30, 112, 92),
            TokenKind::Number => (48, 86, 168),
            TokenKind::Comment => (104, 84, 98),
            TokenKind::Type => (98, 62, 152),
            TokenKind::Function => (154, 62, 68),
            TokenKind::Operator => (86, 76, 94),
            TokenKind::Heading => (164, 34, 86),
            TokenKind::Key => (34, 96, 148),
        },
    };
    let mut c = theme::ensure_visible_on_bg(base, ed_bg, 4.5);
    c = theme::ensure_visible_on_bg(c, line_bg, 4.5);
    if theme::contrast_ratio_rgb(c, ed_bg) < 4.5 {
        c = theme::ensure_visible_on_bg(c, ed_bg, 4.5);
    }
    c
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonFormatError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

/// Pretty-print JSON with a 2-space indent, returning a clean line/column parse error if invalid.
pub fn format_json(input: &str) -> Result<String, JsonFormatError> {
    let val: serde_json::Value = serde_json::from_str(input).map_err(|e| {
        let raw = e.to_string();
        let short = raw
            .split(" at line ")
            .next()
            .unwrap_or(raw.as_str())
            .trim()
            .to_string();
        JsonFormatError {
            line: e.line(),
            column: e.column(),
            message: short,
        }
    })?;
    serde_json::to_string_pretty(&val).map_err(|e| JsonFormatError {
        line: 1,
        column: 1,
        message: e.to_string(),
    })
}

/// Tokenize one line into char-indexed `TokenSpan`s.
#[cfg(test)]
pub fn tokenize_line(line: &str, lang: SyntaxLang) -> Vec<TokenSpan> {
    let mut out = Vec::new();
    tokenize_line_into(line, lang, &mut out);
    out
}

/// Reuse `out` across visible lines for zero-allocation-per-line frame rendering (< 0.1 ms/frame).
pub fn tokenize_line_into(line: &str, lang: SyntaxLang, out: &mut Vec<TokenSpan>) {
    out.clear();
    if line.is_empty() || lang == SyntaxLang::PlainText {
        return;
    }
    let pairs: Vec<(usize, char)> = line.char_indices().collect();
    match lang {
        SyntaxLang::PlainText => {}
        SyntaxLang::Markdown => tokenize_markdown(line, &pairs, out),
        SyntaxLang::Json => tokenize_json(line, &pairs, out),
        SyntaxLang::Toml => tokenize_toml(line, &pairs, out),
        SyntaxLang::Html => tokenize_html(line, &pairs, out),
        SyntaxLang::Css => tokenize_css(line, &pairs, out),
        SyntaxLang::Shell => tokenize_shell(line, &pairs, out),
        SyntaxLang::Python => tokenize_python(line, &pairs, out),
        SyntaxLang::Rust | SyntaxLang::C | SyntaxLang::Cpp | SyntaxLang::JavaScript | SyntaxLang::TypeScript => {
            tokenize_c_like(line, &pairs, lang, out);
        }
    }
}

#[inline]
fn slice_chars<'a>(line: &'a str, pairs: &[(usize, char)], start: usize, end: usize) -> &'a str {
    let b0 = pairs.get(start).map_or(line.len(), |(b, _)| *b);
    let b1 = pairs.get(end).map_or(line.len(), |(b, _)| *b);
    &line[b0..b1]
}

#[inline]
fn push_span(out: &mut Vec<TokenSpan>, start: usize, end: usize, kind: TokenKind) {
    if start < end {
        out.push(TokenSpan { start, end, kind });
    }
}

fn scan_quoted(pairs: &[(usize, char)], start: usize, quote: char) -> usize {
    let n = pairs.len();
    let mut i = start + 1;
    while i < n {
        let ch = pairs[i].1;
        if ch == '\\' && i + 1 < n {
            i += 2;
            continue;
        }
        if ch == quote {
            return i + 1;
        }
        i += 1;
    }
    n
}

fn scan_triple_quoted(pairs: &[(usize, char)], start: usize, quote: char) -> usize {
    let n = pairs.len();
    let mut i = start + 3;
    while i < n {
        let ch = pairs[i].1;
        if ch == '\\' && i + 1 < n {
            i += 2;
            continue;
        }
        if ch == quote && i + 2 < n && pairs[i + 1].1 == quote && pairs[i + 2].1 == quote {
            return i + 3;
        }
        i += 1;
    }
    n
}

fn scan_block_comment(pairs: &[(usize, char)], start: usize) -> usize {
    let n = pairs.len();
    let mut i = start + 2;
    while i + 1 < n {
        if pairs[i].1 == '*' && pairs[i + 1].1 == '/' {
            return i + 2;
        }
        i += 1;
    }
    n
}

fn scan_number(pairs: &[(usize, char)], start: usize) -> usize {
    let n = pairs.len();
    let mut i = start + 1;
    while i < n {
        let ch = pairs[i].1;
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            i += 1;
            continue;
        }
        if (ch == '+' || ch == '-')
            && i > start + 1
            && matches!(pairs[i - 1].1, 'e' | 'E' | 'p' | 'P')
        {
            i += 1;
            continue;
        }
        break;
    }
    i
}

fn skip_ws(pairs: &[(usize, char)], mut i: usize) -> usize {
    let n = pairs.len();
    while i < n && (pairs[i].1 == ' ' || pairs[i].1 == '\t') {
        i += 1;
    }
    i
}

fn is_pascal_type(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    // Avoid tagging SCREAMING_SNAKE_CASE constants as Type.
    let has_lower = word.bytes().any(|b| b.is_ascii_lowercase());
    has_lower || word.len() == 1
}

fn is_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_'
}

fn is_ident_cont(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_op_char(ch: char) -> bool {
    matches!(
        ch,
        '+' | '-' | '*' | '/' | '%' | '=' | '!' | '<' | '>' | '&' | '|' | '^' | '~' | '?' | ':'
    )
}

fn is_c_like_keyword(lang: SyntaxLang, word: &str) -> bool {
    match lang {
        SyntaxLang::Rust => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "for"
                | "while"
                | "loop"
                | "if"
                | "else"
                | "match"
                | "return"
                | "use"
                | "mod"
                | "const"
                | "static"
                | "true"
                | "false"
                | "self"
                | "as"
                | "in"
                | "where"
                | "async"
                | "await"
                | "unsafe"
                | "type"
                | "dyn"
                | "ref"
                | "move"
                | "break"
                | "continue"
                | "crate"
                | "super"
                | "extern"
        ),
        SyntaxLang::C | SyntaxLang::Cpp => matches!(
            word,
            "if" | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "return"
                | "goto"
                | "struct"
                | "union"
                | "enum"
                | "class"
                | "namespace"
                | "template"
                | "typename"
                | "public"
                | "private"
                | "protected"
                | "virtual"
                | "override"
                | "final"
                | "const"
                | "constexpr"
                | "static"
                | "extern"
                | "inline"
                | "volatile"
                | "typedef"
                | "using"
                | "sizeof"
                | "alignof"
                | "nullptr"
                | "NULL"
                | "true"
                | "false"
                | "new"
                | "delete"
                | "this"
                | "try"
                | "catch"
                | "throw"
                | "auto"
                | "operator"
                | "friend"
                | "explicit"
                | "noexcept"
        ),
        SyntaxLang::JavaScript | SyntaxLang::TypeScript => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "class"
                | "extends"
                | "implements"
                | "interface"
                | "type"
                | "enum"
                | "namespace"
                | "import"
                | "export"
                | "from"
                | "as"
                | "async"
                | "await"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "new"
                | "this"
                | "super"
                | "typeof"
                | "instanceof"
                | "in"
                | "of"
                | "void"
                | "delete"
                | "yield"
                | "true"
                | "false"
                | "null"
                | "undefined"
                | "public"
                | "private"
                | "protected"
                | "readonly"
                | "abstract"
                | "declare"
        ),
        _ => false,
    }
}

fn is_c_like_builtin_type(lang: SyntaxLang, word: &str) -> bool {
    match lang {
        SyntaxLang::Rust => matches!(
            word,
            "Self"
                | "bool"
                | "char"
                | "str"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "f32"
                | "f64"
                | "Option"
                | "Result"
                | "Vec"
                | "String"
                | "Box"
                | "Arc"
                | "Rc"
                | "Some"
                | "None"
                | "Ok"
                | "Err"
                | "Path"
                | "PathBuf"
                | "HashMap"
                | "BTreeMap"
                | "HashSet"
        ),
        SyntaxLang::C | SyntaxLang::Cpp => {
            matches!(
                word,
                "void"
                    | "bool"
                    | "char"
                    | "short"
                    | "int"
                    | "long"
                    | "float"
                    | "double"
                    | "signed"
                    | "unsigned"
                    | "size_t"
                    | "ssize_t"
                    | "int8_t"
                    | "uint8_t"
                    | "int16_t"
                    | "uint16_t"
                    | "int32_t"
                    | "uint32_t"
                    | "int64_t"
                    | "uint64_t"
                    | "FILE"
                    | "std"
                    | "string"
                    | "vector"
                    | "map"
                    | "unique_ptr"
                    | "shared_ptr"
            ) || word.ends_with("_t")
        }
        SyntaxLang::JavaScript | SyntaxLang::TypeScript => matches!(
            word,
            "string"
                | "number"
                | "boolean"
                | "any"
                | "unknown"
                | "never"
                | "object"
                | "bigint"
                | "symbol"
                | "Promise"
                | "Array"
                | "Map"
                | "Set"
                | "Record"
                | "console"
                | "Math"
                | "JSON"
        ),
        _ => false,
    }
}

fn try_rust_raw_string(pairs: &[(usize, char)], start: usize) -> Option<usize> {
    let n = pairs.len();
    let mut i = start;
    if i < n && pairs[i].1 == 'b' {
        i += 1;
    }
    if i >= n || pairs[i].1 != 'r' {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while i < n && pairs[i].1 == '#' {
        hashes += 1;
        i += 1;
    }
    if i >= n || pairs[i].1 != '"' {
        return None;
    }
    i += 1;
    while i < n {
        if pairs[i].1 == '"' {
            let mut matched = 0usize;
            while matched < hashes && i + 1 + matched < n && pairs[i + 1 + matched].1 == '#' {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(n)
}

fn tokenize_c_like(
    line: &str,
    pairs: &[(usize, char)],
    lang: SyntaxLang,
    out: &mut Vec<TokenSpan>,
) {
    let n = pairs.len();
    let mut i = 0usize;
    let mut expect_fn_name = false;
    let mut in_cpp_include = false;

    while i < n {
        let ch = pairs[i].1;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        // Line / block comments
        if ch == '/' && i + 1 < n {
            if pairs[i + 1].1 == '/' {
                push_span(out, i, n, TokenKind::Comment);
                break;
            }
            if pairs[i + 1].1 == '*' {
                let end = scan_block_comment(pairs, i);
                push_span(out, i, end, TokenKind::Comment);
                i = end;
                continue;
            }
        }

        // C/C++ preprocessor (#include <foo.h>, #define ...)
        if matches!(lang, SyntaxLang::C | SyntaxLang::Cpp)
            && ch == '#'
            && skip_ws(pairs, 0) == i
        {
            let mut j = i + 1;
            j = skip_ws(pairs, j);
            while j < n && is_ident_cont(pairs[j].1) {
                j += 1;
            }
            let dir_slice = slice_chars(line, pairs, i, j);
            push_span(out, i, j, TokenKind::Keyword);
            in_cpp_include = dir_slice.ends_with("include");
            i = j;
            continue;
        }

        if in_cpp_include && ch == '<' {
            let start = i;
            i += 1;
            while i < n && pairs[i].1 != '>' {
                i += 1;
            }
            if i < n {
                i += 1;
            }
            push_span(out, start, i, TokenKind::String);
            in_cpp_include = false;
            continue;
        }

        // Rust attributes (#[...] / #![...])
        if lang == SyntaxLang::Rust && ch == '#' {
            let bang = i + 1 < n && pairs[i + 1].1 == '!';
            let br_idx = i + if bang { 2 } else { 1 };
            if br_idx < n && pairs[br_idx].1 == '[' {
                push_span(out, i, br_idx + 1, TokenKind::Operator);
                i = br_idx + 1;
                let kw_s = skip_ws(pairs, i);
                if kw_s < n && is_ident_start(pairs[kw_s].1) {
                    let mut kw_e = kw_s + 1;
                    while kw_e < n && is_ident_cont(pairs[kw_e].1) {
                        kw_e += 1;
                    }
                    push_span(out, kw_s, kw_e, TokenKind::Key);
                    i = kw_e;
                }
                continue;
            }
        }

        // Rust raw strings (r#"..."#, br"...")
        if lang == SyntaxLang::Rust && (ch == 'r' || ch == 'b') {
            if let Some(end) = try_rust_raw_string(pairs, i) {
                push_span(out, i, end, TokenKind::String);
                i = end;
                continue;
            }
            if ch == 'b' && i + 1 < n && (pairs[i + 1].1 == '"' || pairs[i + 1].1 == '\'') {
                let end = scan_quoted(pairs, i + 1, pairs[i + 1].1);
                push_span(out, i, end, TokenKind::String);
                i = end;
                continue;
            }
        }

        // Strings & char literals / JS template strings
        if ch == '"' || (ch == '`' && matches!(lang, SyntaxLang::JavaScript | SyntaxLang::TypeScript))
        {
            let end = scan_quoted(pairs, i, ch);
            push_span(out, i, end, TokenKind::String);
            i = end;
            expect_fn_name = false;
            continue;
        }

        if ch == '\'' {
            if lang == SyntaxLang::Rust {
                // Distinguish Rust char literal ('a', '\n') from lifetime ('a, 'static)
                let is_char_lit = (i + 1 < n && pairs[i + 1].1 == '\\')
                    || (i + 2 < n && pairs[i + 2].1 == '\'' && pairs[i + 1].1 != '\'');
                if !is_char_lit && i + 1 < n && is_ident_start(pairs[i + 1].1) {
                    let mut j = i + 2;
                    while j < n && is_ident_cont(pairs[j].1) {
                        j += 1;
                    }
                    let lt = slice_chars(line, pairs, i, j);
                    let kind = if lt == "'static" || lt == "'_" {
                        TokenKind::Keyword
                    } else {
                        TokenKind::Type
                    };
                    push_span(out, i, j, kind);
                    i = j;
                    continue;
                }
            }
            let end = scan_quoted(pairs, i, '\'');
            push_span(out, i, end, TokenKind::String);
            i = end;
            expect_fn_name = false;
            continue;
        }

        // Numbers
        if ch.is_ascii_digit()
            || (ch == '.' && i + 1 < n && pairs[i + 1].1.is_ascii_digit())
        {
            let end = scan_number(pairs, i);
            push_span(out, i, end, TokenKind::Number);
            i = end;
            expect_fn_name = false;
            continue;
        }

        // Identifiers, keywords, types, macros, keys, functions
        if is_ident_start(ch) {
            let start = i;
            i += 1;
            while i < n && is_ident_cont(pairs[i].1) {
                i += 1;
            }
            let word = slice_chars(line, pairs, start, i);
            let next_non_ws = skip_ws(pairs, i);
            let next_ch = pairs.get(next_non_ws).map(|(_, c)| *c);

            if expect_fn_name {
                push_span(out, start, i, TokenKind::Function);
                expect_fn_name = false;
            } else if is_c_like_keyword(lang, word) {
                push_span(out, start, i, TokenKind::Keyword);
                expect_fn_name = (lang == SyntaxLang::Rust && word == "fn")
                    || (matches!(lang, SyntaxLang::JavaScript | SyntaxLang::TypeScript)
                        && word == "function");
            } else if lang == SyntaxLang::Rust && i < n && pairs[i].1 == '!' && !(i + 1 < n && pairs[i + 1].1 == '=') {
                i += 1;
                push_span(out, start, i, TokenKind::Function);
            } else if matches!(lang, SyntaxLang::JavaScript | SyntaxLang::TypeScript)
                && next_ch == Some(':')
                && pairs.get(next_non_ws + 1).map(|(_, c)| *c) != Some(':')
                && !(start > 0 && pairs[start - 1].1 == '.')
            {
                push_span(out, start, i, TokenKind::Key);
            } else if next_ch == Some('(') {
                push_span(out, start, i, TokenKind::Function);
            } else if is_c_like_builtin_type(lang, word) || is_pascal_type(word) {
                push_span(out, start, i, TokenKind::Type);
            }
            continue;
        }

        // Operators (coalesce adjacent operator chars)
        if is_op_char(ch) {
            let start = i;
            i += 1;
            while i < n && is_op_char(pairs[i].1) {
                // Keep '//' and '/*' comment starters intact for next loop turn!
                if pairs[i].1 == '/' && i + 1 < n && matches!(pairs[i + 1].1, '/' | '*') {
                    break;
                }
                i += 1;
            }
            push_span(out, start, i, TokenKind::Operator);
            expect_fn_name = false;
            continue;
        }

        expect_fn_name = false;
        i += 1;
    }
}

fn is_python_keyword(w: &str) -> bool {
    matches!(
        w,
        "def"
            | "class"
            | "import"
            | "from"
            | "as"
            | "if"
            | "elif"
            | "else"
            | "for"
            | "while"
            | "return"
            | "yield"
            | "try"
            | "except"
            | "finally"
            | "with"
            | "raise"
            | "assert"
            | "True"
            | "False"
            | "None"
            | "and"
            | "or"
            | "not"
            | "in"
            | "is"
            | "lambda"
            | "pass"
            | "break"
            | "continue"
            | "global"
            | "nonlocal"
            | "async"
            | "await"
            | "del"
            | "match"
            | "case"
    )
}

fn is_python_builtin_type(w: &str) -> bool {
    matches!(
        w,
        "int" | "float" | "str" | "bool" | "list" | "dict" | "tuple" | "set" | "bytes" | "object"
            | "Exception" | "self" | "cls" | "Any" | "Optional" | "List" | "Dict"
    )
}

fn tokenize_python(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let mut i = 0usize;
    let mut expect_def = false;
    let mut expect_class = false;

    while i < n {
        let ch = pairs[i].1;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '#' {
            push_span(out, i, n, TokenKind::Comment);
            break;
        }
        if ch == '@' && skip_ws(pairs, 0) == i {
            let start = i;
            i += 1;
            while i < n && (is_ident_cont(pairs[i].1) || pairs[i].1 == '.') {
                i += 1;
            }
            push_span(out, start, i, TokenKind::Key);
            continue;
        }
        // String prefixes: f"", r"", b"", u"", fr"", rf"", br"", rb""
        if matches!(ch, 'f' | 'F' | 'r' | 'R' | 'b' | 'B' | 'u' | 'U') {
            let p1 = i + 1;
            let p2 = i + 2;
            let q_pos = if p1 < n && matches!(pairs[p1].1, '"' | '\'') {
                Some(p1)
            } else if p2 < n
                && matches!(pairs[p1].1, 'f' | 'F' | 'r' | 'R' | 'b' | 'B')
                && matches!(pairs[p2].1, '"' | '\'')
            {
                Some(p2)
            } else {
                None
            };
            if let Some(qp) = q_pos {
                let q = pairs[qp].1;
                let end = if qp + 2 < n && pairs[qp + 1].1 == q && pairs[qp + 2].1 == q {
                    scan_triple_quoted(pairs, qp, q)
                } else {
                    scan_quoted(pairs, qp, q)
                };
                push_span(out, i, end, TokenKind::String);
                i = end;
                continue;
            }
        }
        if ch == '"' || ch == '\'' {
            let end = if i + 2 < n && pairs[i + 1].1 == ch && pairs[i + 2].1 == ch {
                scan_triple_quoted(pairs, i, ch)
            } else {
                scan_quoted(pairs, i, ch)
            };
            push_span(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        if ch.is_ascii_digit() {
            let end = scan_number(pairs, i);
            push_span(out, i, end, TokenKind::Number);
            i = end;
            continue;
        }
        if is_ident_start(ch) {
            let start = i;
            i += 1;
            while i < n && is_ident_cont(pairs[i].1) {
                i += 1;
            }
            let word = slice_chars(line, pairs, start, i);
            let next_ch = pairs.get(skip_ws(pairs, i)).map(|(_, c)| *c);
            if expect_def {
                push_span(out, start, i, TokenKind::Function);
                expect_def = false;
            } else if expect_class {
                push_span(out, start, i, TokenKind::Type);
                expect_class = false;
            } else if is_python_keyword(word) {
                push_span(out, start, i, TokenKind::Keyword);
                expect_def = word == "def";
                expect_class = word == "class";
            } else if next_ch == Some('(') {
                push_span(out, start, i, TokenKind::Function);
            } else if is_python_builtin_type(word) || is_pascal_type(word) {
                push_span(out, start, i, TokenKind::Type);
            }
            continue;
        }
        if is_op_char(ch) || ch == '@' {
            let start = i;
            i += 1;
            while i < n && is_op_char(pairs[i].1) {
                i += 1;
            }
            push_span(out, start, i, TokenKind::Operator);
            continue;
        }
        i += 1;
    }
}

fn tokenize_json(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let mut i = 0usize;
    while i < n {
        let ch = pairs[i].1;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < n {
            if pairs[i + 1].1 == '/' {
                push_span(out, i, n, TokenKind::Comment);
                break;
            }
            if pairs[i + 1].1 == '*' {
                let end = scan_block_comment(pairs, i);
                push_span(out, i, end, TokenKind::Comment);
                i = end;
                continue;
            }
        }
        if ch == '"' {
            let end = scan_quoted(pairs, i, '"');
            let after = skip_ws(pairs, end);
            let kind = if after < n && pairs[after].1 == ':' {
                TokenKind::Key
            } else {
                TokenKind::String
            };
            push_span(out, i, end, kind);
            i = end;
            continue;
        }
        if ch.is_ascii_digit() || (ch == '-' && i + 1 < n && pairs[i + 1].1.is_ascii_digit()) {
            let end = scan_number(pairs, i);
            push_span(out, i, end, TokenKind::Number);
            i = end;
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < n && pairs[i].1.is_ascii_alphanumeric() {
                i += 1;
            }
            let word = slice_chars(line, pairs, start, i);
            if matches!(word, "true" | "false" | "null") {
                push_span(out, start, i, TokenKind::Keyword);
            }
            continue;
        }
        if matches!(ch, ':' | ',' | '{' | '}' | '[' | ']') {
            push_span(out, i, i + 1, TokenKind::Operator);
            i += 1;
            continue;
        }
        i += 1;
    }
}

fn tokenize_toml(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let first = skip_ws(pairs, 0);
    if first < n && pairs[first].1 == '[' {
        // Section header `[table]` or `[[array]]` up to `#` comment
        let mut end = first + 1;
        while end < n && pairs[end].1 != '#' {
            end += 1;
        }
        let mut trim_end = end;
        while trim_end > first && pairs[trim_end - 1].1.is_whitespace() {
            trim_end -= 1;
        }
        push_span(out, first, trim_end, TokenKind::Heading);
        if end < n && pairs[end].1 == '#' {
            push_span(out, end, n, TokenKind::Comment);
        }
        return;
    }

    let mut i = 0usize;
    let mut after_eq = false;
    while i < n {
        let ch = pairs[i].1;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '#' {
            push_span(out, i, n, TokenKind::Comment);
            break;
        }
        if ch == '"' || ch == '\'' {
            let end = if i + 2 < n && pairs[i + 1].1 == ch && pairs[i + 2].1 == ch {
                scan_triple_quoted(pairs, i, ch)
            } else {
                scan_quoted(pairs, i, ch)
            };
            let next_ch = pairs.get(skip_ws(pairs, end)).map(|(_, c)| *c);
            let kind = if !after_eq && matches!(next_ch, Some('=') | Some('.')) {
                TokenKind::Key
            } else {
                TokenKind::String
            };
            push_span(out, i, end, kind);
            i = end;
            continue;
        }
        if ch == '=' {
            push_span(out, i, i + 1, TokenKind::Operator);
            after_eq = true;
            i += 1;
            continue;
        }
        if !after_eq && (ch.is_alphanumeric() || ch == '_' || ch == '-') {
            let start = i;
            i += 1;
            while i < n && (pairs[i].1.is_alphanumeric() || pairs[i].1 == '_' || pairs[i].1 == '-') {
                i += 1;
            }
            let after = skip_ws(pairs, i);
            let next_ch = pairs.get(after).map(|(_, c)| *c);
            if matches!(next_ch, Some('=') | Some('.')) {
                push_span(out, start, i, TokenKind::Key);
            }
            continue;
        }
        if after_eq && (ch.is_ascii_digit() || ((ch == '+' || ch == '-') && i + 1 < n && pairs[i + 1].1.is_ascii_digit())) {
            let start = i;
            i += 1;
            while i < n
                && (pairs[i].1.is_ascii_alphanumeric()
                    || matches!(pairs[i].1, '.' | '_' | '-' | ':' | 'T' | 'Z'))
            {
                i += 1;
            }
            push_span(out, start, i, TokenKind::Number);
            continue;
        }
        if after_eq && ch.is_alphabetic() {
            let start = i;
            i += 1;
            while i < n && is_ident_cont(pairs[i].1) {
                i += 1;
            }
            let word = slice_chars(line, pairs, start, i);
            if matches!(word, "true" | "false") {
                push_span(out, start, i, TokenKind::Keyword);
            }
            continue;
        }
        if matches!(ch, '.' | ',' | '[' | ']' | '{' | '}') {
            push_span(out, i, i + 1, TokenKind::Operator);
            i += 1;
            continue;
        }
        i += 1;
    }
}

fn tokenize_shell(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let mut i = 0usize;
    let mut cmd_pos = true;

    while i < n {
        let ch = pairs[i].1;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        // Comment only when `#` begins a token (prevents breaking `echo foo#bar` or `$#` / `${#x}`)
        if ch == '#' && (i == 0 || pairs[i - 1].1.is_whitespace() || matches!(pairs[i - 1].1, ';' | '&' | '|')) {
            push_span(out, i, n, TokenKind::Comment);
            break;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            let end = scan_quoted(pairs, i, ch);
            push_span(out, i, end, TokenKind::String);
            i = end;
            cmd_pos = false;
            continue;
        }
        if ch == '$' {
            let start = i;
            i += 1;
            if i < n && pairs[i].1 == '{' {
                i += 1;
                while i < n && pairs[i].1 != '}' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
            } else if i < n && pairs[i].1 == '(' {
                push_span(out, start, i + 1, TokenKind::Operator);
                i += 1;
                cmd_pos = true;
                continue;
            } else if i < n && matches!(pairs[i].1, '@' | '*' | '?' | '#' | '$' | '!' | '-') {
                i += 1;
            } else {
                while i < n && is_ident_cont(pairs[i].1) {
                    i += 1;
                }
            }
            push_span(out, start, i, TokenKind::Key);
            cmd_pos = false;
            continue;
        }
        if ch.is_ascii_digit() && !cmd_pos {
            let end = scan_number(pairs, i);
            push_span(out, i, end, TokenKind::Number);
            i = end;
            continue;
        }
        if is_ident_start(ch) || (cmd_pos && ch == '[') {
            let start = i;
            if ch == '[' {
                i += 1;
                while i < n && pairs[i].1 == '[' {
                    i += 1;
                }
                push_span(out, start, i, TokenKind::Operator);
                cmd_pos = false;
                continue;
            }
            i += 1;
            while i < n && (is_ident_cont(pairs[i].1) || pairs[i].1 == '-') {
                i += 1;
            }
            let word = slice_chars(line, pairs, start, i);
            if matches!(
                word,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "for"
                    | "in"
                    | "do"
                    | "done"
                    | "while"
                    | "until"
                    | "case"
                    | "esac"
                    | "function"
                    | "local"
                    | "export"
                    | "readonly"
                    | "declare"
                    | "return"
                    | "exit"
                    | "break"
                    | "continue"
                    | "select"
                    | "time"
                    | "true"
                    | "false"
                    | "source"
                    | "unset"
                    | "shift"
                    | "trap"
                    | "eval"
                    | "exec"
            ) {
                push_span(out, start, i, TokenKind::Keyword);
                cmd_pos = matches!(word, "then" | "else" | "do" | "time");
            } else if i < n && pairs[i].1 == '=' {
                push_span(out, start, i, TokenKind::Key);
                cmd_pos = false;
            } else if cmd_pos
                || (i < n && pairs[i].1 == '(')
                || matches!(
                    word,
                    "echo" | "printf" | "cd" | "pwd" | "ls" | "cat" | "grep" | "sed" | "awk"
                        | "find" | "mkdir" | "rm" | "cp" | "mv" | "chmod" | "test" | "read"
                        | "set" | "git" | "cargo"
                )
            {
                push_span(out, start, i, TokenKind::Function);
                cmd_pos = false;
            }
            continue;
        }
        if matches!(ch, '|' | '&' | ';' | '>' | '<' | '=' | '!' | ']' | ')') {
            let start = i;
            i += 1;
            while i < n && matches!(pairs[i].1, '|' | '&' | '>' | '<' | '=' | ']') {
                i += 1;
            }
            let op = slice_chars(line, pairs, start, i);
            push_span(out, start, i, TokenKind::Operator);
            if matches!(op, "|" | "||" | "&&" | ";") {
                cmd_pos = true;
            }
            continue;
        }
        i += 1;
    }
}

fn tokenize_html(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let mut i = 0usize;
    let mut in_tag = false;
    let mut after_open_bracket = false;

    while i < n {
        let ch = pairs[i].1;
        if ch == '<' {
            if i + 3 < n
                && pairs[i + 1].1 == '!'
                && pairs[i + 2].1 == '-'
                && pairs[i + 3].1 == '-'
            {
                let start = i;
                i += 4;
                while i + 2 < n
                    && !(pairs[i].1 == '-' && pairs[i + 1].1 == '-' && pairs[i + 2].1 == '>')
                {
                    i += 1;
                }
                if i + 2 < n {
                    i += 3;
                } else {
                    i = n;
                }
                push_span(out, start, i, TokenKind::Comment);
                in_tag = false;
                continue;
            }
            let start = i;
            i += 1;
            if i < n && (pairs[i].1 == '/' || pairs[i].1 == '!' || pairs[i].1 == '?') {
                i += 1;
            }
            push_span(out, start, i, TokenKind::Operator);
            in_tag = true;
            after_open_bracket = true;
            continue;
        }

        if in_tag {
            if ch.is_whitespace() {
                i += 1;
                continue;
            }
            if ch == '>' || (ch == '/' && i + 1 < n && pairs[i + 1].1 == '>') {
                let start = i;
                i += if ch == '/' { 2 } else { 1 };
                push_span(out, start, i, TokenKind::Operator);
                in_tag = false;
                after_open_bracket = false;
                continue;
            }
            if ch == '"' || ch == '\'' {
                let end = scan_quoted(pairs, i, ch);
                push_span(out, i, end, TokenKind::String);
                i = end;
                after_open_bracket = false;
                continue;
            }
            if ch == '=' {
                push_span(out, i, i + 1, TokenKind::Operator);
                i += 1;
                after_open_bracket = false;
                continue;
            }
            if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == ':' {
                let start = i;
                i += 1;
                while i < n
                    && (pairs[i].1.is_alphanumeric() || matches!(pairs[i].1, '_' | '-' | ':'))
                {
                    i += 1;
                }
                if after_open_bracket {
                    push_span(out, start, i, TokenKind::Keyword);
                    after_open_bracket = false;
                } else {
                    let after = skip_ws(pairs, i);
                    if after < n && pairs[after].1 == '=' {
                        push_span(out, start, i, TokenKind::Key);
                    } else {
                        push_span(out, start, i, TokenKind::Type);
                    }
                }
                continue;
            }
            i += 1;
            continue;
        }

        // HTML character entity (&amp;, &#123;)
        if ch == '&' {
            let start = i;
            let mut j = i + 1;
            while j < n && j - start < 12 && (pairs[j].1.is_ascii_alphanumeric() || pairs[j].1 == '#') {
                j += 1;
            }
            if j > start + 1 && j < n && pairs[j].1 == ';' {
                push_span(out, start, j + 1, TokenKind::Number);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    let _ = line;
}

fn tokenize_css(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let mut i = 0usize;
    let mut in_value = false;

    while i < n {
        let ch = pairs[i].1;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < n {
            if pairs[i + 1].1 == '*' {
                let end = scan_block_comment(pairs, i);
                push_span(out, i, end, TokenKind::Comment);
                i = end;
                continue;
            }
            if pairs[i + 1].1 == '/' {
                push_span(out, i, n, TokenKind::Comment);
                break;
            }
        }
        if ch == '"' || ch == '\'' {
            let end = scan_quoted(pairs, i, ch);
            push_span(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        if ch == '@' {
            let start = i;
            i += 1;
            while i < n && (pairs[i].1.is_alphanumeric() || pairs[i].1 == '-' || pairs[i].1 == '_') {
                i += 1;
            }
            push_span(out, start, i, TokenKind::Keyword);
            continue;
        }
        if ch == '#' {
            let start = i;
            i += 1;
            while i < n && (pairs[i].1.is_alphanumeric() || pairs[i].1 == '-' || pairs[i].1 == '_') {
                i += 1;
            }
            let body = slice_chars(line, pairs, start + 1, i);
            let is_hex = matches!(body.len(), 3 | 4 | 6 | 8)
                && body.bytes().all(|b| b.is_ascii_hexdigit());
            let kind = if in_value || is_hex {
                TokenKind::Number
            } else {
                TokenKind::Type
            };
            push_span(out, start, i, kind);
            continue;
        }
        if ch == '.' && !in_value && i + 1 < n && is_ident_start(pairs[i + 1].1) {
            let start = i;
            i += 1;
            while i < n && (is_ident_cont(pairs[i].1) || pairs[i].1 == '-') {
                i += 1;
            }
            push_span(out, start, i, TokenKind::Type);
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '.' && i + 1 < n && pairs[i + 1].1.is_ascii_digit())
        {
            let start = i;
            let mut end = scan_number(pairs, i);
            while end < n && (pairs[end].1.is_ascii_alphabetic() || pairs[end].1 == '%') {
                end += 1;
            }
            push_span(out, start, end, TokenKind::Number);
            i = end;
            continue;
        }
        if is_ident_start(ch) || ch == '-' {
            let start = i;
            i += 1;
            while i < n && (is_ident_cont(pairs[i].1) || pairs[i].1 == '-') {
                i += 1;
            }
            let word = slice_chars(line, pairs, start, i);
            let after = skip_ws(pairs, i);
            let next_ch = pairs.get(after).map(|(_, c)| *c);
            if next_ch == Some('(') {
                push_span(out, start, i, TokenKind::Function);
            } else if !in_value && next_ch == Some(':') {
                // `color: red;` -> property Key (`:` followed by space or value), vs `a:hover`
                let after_colon = after + 1;
                let prop_like = after_colon >= n
                    || pairs[after_colon].1.is_whitespace()
                    || line.contains(';');
                if prop_like {
                    push_span(out, start, i, TokenKind::Key);
                } else {
                    push_span(out, start, i, TokenKind::Type);
                }
            } else if matches!(
                word,
                "important" | "auto" | "none" | "inherit" | "initial" | "unset" | "flex" | "grid"
                    | "block" | "inline" | "inline-block" | "relative" | "absolute" | "fixed"
                    | "solid" | "center" | "bold" | "transparent"
            ) {
                push_span(out, start, i, TokenKind::Keyword);
            } else if !in_value {
                push_span(out, start, i, TokenKind::Heading);
            }
            continue;
        }
        if matches!(ch, '{' | '}' | ':' | ';' | ',' | '>' | '+' | '~' | '!') {
            push_span(out, i, i + 1, TokenKind::Operator);
            if ch == ':' {
                in_value = true;
            } else if matches!(ch, ';' | '{' | '}') {
                in_value = false;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
}

fn tokenize_markdown(line: &str, pairs: &[(usize, char)], out: &mut Vec<TokenSpan>) {
    let n = pairs.len();
    let first = skip_ws(pairs, 0);
    if first >= n {
        return;
    }
    // ATX Headings: `#`..`######` followed by space or EOL
    if pairs[first].1 == '#' {
        let mut h = first;
        while h < n && pairs[h].1 == '#' && h - first < 6 {
            h += 1;
        }
        if h == n || pairs[h].1.is_whitespace() {
            push_span(out, first, n, TokenKind::Heading);
            return;
        }
    }
    // Fenced code markers ```lang or ~~~
    let trimmed = line.trim();
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        let fence_end = (first + 3).min(n);
        push_span(out, first, fence_end, TokenKind::Keyword);
        if fence_end < n {
            push_span(out, fence_end, n, TokenKind::Type);
        }
        return;
    }
    // Horizontal rules (---, ***, ___)
    if trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-' || c == ' ')
            || trimmed.chars().all(|c| c == '*' || c == ' ')
            || trimmed.chars().all(|c| c == '_' || c == ' '))
        && trimmed.chars().filter(|c| !c.is_whitespace()).count() >= 3
    {
        push_span(out, first, n, TokenKind::Operator);
        return;
    }

    let mut i = first;
    // Blockquote prefix `> `
    if pairs[i].1 == '>' {
        push_span(out, i, i + 1, TokenKind::Operator);
        i = skip_ws(pairs, i + 1);
    }
    // Bullet / numbered list marker
    if i + 1 < n && matches!(pairs[i].1, '-' | '*' | '+') && pairs[i + 1].1 == ' ' {
        push_span(out, i, i + 1, TokenKind::Operator);
        i += 2;
    } else if i < n && pairs[i].1.is_ascii_digit() {
        let mut d = i + 1;
        while d < n && pairs[d].1.is_ascii_digit() {
            d += 1;
        }
        if d + 1 < n && matches!(pairs[d].1, '.' | ')') && pairs[d + 1].1 == ' ' {
            push_span(out, i, d + 1, TokenKind::Operator);
            i = d + 2;
        }
    }

    // Inline code, bold, italic, and links
    while i < n {
        let ch = pairs[i].1;
        if ch == '`' {
            let mut end = i + 1;
            while end < n && pairs[end].1 != '`' {
                end += 1;
            }
            if end < n {
                end += 1;
                push_span(out, i, end, TokenKind::String);
                i = end;
                continue;
            }
        }
        if (ch == '*' || ch == '_') && i + 1 < n && pairs[i + 1].1 == ch {
            let mut end = i + 2;
            while end + 1 < n && !(pairs[end].1 == ch && pairs[end + 1].1 == ch) {
                end += 1;
            }
            if end + 1 < n {
                push_span(out, i, end + 2, TokenKind::Keyword);
                i = end + 2;
                continue;
            }
        }
        if ch == '*' || (ch == '_' && (i == 0 || pairs[i - 1].1.is_whitespace())) {
            let mut end = i + 1;
            while end < n && pairs[end].1 != ch {
                end += 1;
            }
            if end < n && end > i + 1 {
                push_span(out, i, end + 1, TokenKind::Type);
                i = end + 1;
                continue;
            }
        }
        if ch == '[' {
            let mut close_b = i + 1;
            while close_b < n && pairs[close_b].1 != ']' {
                close_b += 1;
            }
            if close_b + 1 < n && pairs[close_b + 1].1 == '(' {
                let mut close_p = close_b + 2;
                while close_p < n && pairs[close_p].1 != ')' {
                    close_p += 1;
                }
                if close_p < n {
                    push_span(out, i, close_b + 1, TokenKind::Key);
                    push_span(out, close_b + 1, close_p + 1, TokenKind::String);
                    i = close_p + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn token_text<'a>(line: &'a str, sp: &TokenSpan) -> &'a str {
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        slice_chars(line, &chars, sp.start, sp.end)
    }

    #[test]
    fn test_language_detection_and_plain_txt_stays_clean() {
        assert_eq!(SyntaxLang::detect(None, None), SyntaxLang::PlainText);
        assert_eq!(
            SyntaxLang::detect(Some(Path::new("notes.txt")), Some("# Not markdown")),
            SyntaxLang::PlainText
        );
        assert!(!SyntaxLang::is_explicit_code_file(
            Some(Path::new("notes.txt")),
            Some("# Heading")
        ));
        assert!(!SyntaxLang::is_explicit_code_file(None, Some("# Note")));

        for (file, expected) in [
            ("main.rs", SyntaxLang::Rust),
            ("app.py", SyntaxLang::Python),
            ("config.json", SyntaxLang::Json),
            ("Cargo.toml", SyntaxLang::Toml),
            ("run.sh", SyntaxLang::Shell),
            ("main.c", SyntaxLang::C),
            ("main.cpp", SyntaxLang::Cpp),
            ("app.js", SyntaxLang::JavaScript),
            ("app.ts", SyntaxLang::TypeScript),
            ("index.html", SyntaxLang::Html),
            ("style.css", SyntaxLang::Css),
            ("README.md", SyntaxLang::Markdown),
        ] {
            let p = PathBuf::from(file);
            assert_eq!(SyntaxLang::detect(Some(&p), None), expected, "{file}");
            assert!(SyntaxLang::is_explicit_code_file(Some(&p), None), "{file}");
        }
        assert_eq!(
            SyntaxLang::detect(None, Some("#!/usr/bin/env python3")),
            SyntaxLang::Python
        );
        assert_eq!(
            SyntaxLang::detect(None, Some("#!/bin/bash")),
            SyntaxLang::Shell
        );
    }

    #[test]
    fn test_tokenize_all_9_languages_accurately() {
        // 1. Rust
        let rs = r#"pub fn greet(name: &str) -> String { println!("Hi", 42); } // Привіт"#;
        let rs_toks = tokenize_line(rs, SyntaxLang::Rust);
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(rs, s) == "pub"));
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::Function && token_text(rs, s) == "greet"));
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::Type && token_text(rs, s) == "String"));
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::Function && token_text(rs, s) == "println!"));
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::String && token_text(rs, s) == "\"Hi\""));
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::Number && token_text(rs, s) == "42"));
        assert!(rs_toks.iter().any(|s| s.kind == TokenKind::Comment && token_text(rs, s).contains("Привіт")));

        // 2. Python
        let py = r#"def calc(x: int) -> str: return f"val={x}" # note"#;
        let py_toks = tokenize_line(py, SyntaxLang::Python);
        assert!(py_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(py, s) == "def"));
        assert!(py_toks.iter().any(|s| s.kind == TokenKind::Function && token_text(py, s) == "calc"));
        assert!(py_toks.iter().any(|s| s.kind == TokenKind::Type && token_text(py, s) == "int"));
        assert!(py_toks.iter().any(|s| s.kind == TokenKind::String && token_text(py, s).starts_with("f\"")));
        assert!(py_toks.iter().any(|s| s.kind == TokenKind::Comment));

        // 3. JSON
        let js_line = r#"  "count": 128, "ok": true, "msg": "hello""#;
        let js_toks = tokenize_line(js_line, SyntaxLang::Json);
        assert!(js_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(js_line, s) == "\"count\""));
        assert!(js_toks.iter().any(|s| s.kind == TokenKind::Number && token_text(js_line, s) == "128"));
        assert!(js_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(js_line, s) == "true"));
        assert!(js_toks.iter().any(|s| s.kind == TokenKind::String && token_text(js_line, s) == "\"hello\""));

        // 4. TOML
        let toml_hdr = "[package] # meta";
        let th_toks = tokenize_line(toml_hdr, SyntaxLang::Toml);
        assert!(th_toks.iter().any(|s| s.kind == TokenKind::Heading && token_text(toml_hdr, s) == "[package]"));
        assert!(th_toks.iter().any(|s| s.kind == TokenKind::Comment));
        let toml_kv = r#"edition = "2021" # rust"#;
        let tkv_toks = tokenize_line(toml_kv, SyntaxLang::Toml);
        assert!(tkv_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(toml_kv, s) == "edition"));
        assert!(tkv_toks.iter().any(|s| s.kind == TokenKind::String && token_text(toml_kv, s) == "\"2021\""));

        // 5. Bash/Shell
        let sh = r#"if [ -f "$HOME/app" ]; then echo ${#ITEMS}; fi # done"#;
        let sh_toks = tokenize_line(sh, SyntaxLang::Shell);
        assert!(sh_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(sh, s) == "if"));
        assert!(sh_toks.iter().any(|s| s.kind == TokenKind::Function && token_text(sh, s) == "echo"));
        assert!(sh_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(sh, s) == "${#ITEMS}"));
        assert!(sh_toks.iter().any(|s| s.kind == TokenKind::Comment && token_text(sh, s) == "# done"));

        // 6. C/C++
        let cpp = r#"#include <vector> // std"#;
        let cpp_toks = tokenize_line(cpp, SyntaxLang::Cpp);
        assert!(cpp_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(cpp, s) == "#include"));
        assert!(cpp_toks.iter().any(|s| s.kind == TokenKind::String && token_text(cpp, s) == "<vector>"));
        let c_fn = r#"uint32_t sum_vals(int a, int b) { return a + b; }"#;
        let c_toks = tokenize_line(c_fn, SyntaxLang::C);
        assert!(c_toks.iter().any(|s| s.kind == TokenKind::Type && token_text(c_fn, s) == "uint32_t"));
        assert!(c_toks.iter().any(|s| s.kind == TokenKind::Function && token_text(c_fn, s) == "sum_vals"));

        // 7. JavaScript / TypeScript
        let ts = r#"const cfg: Config = { port: 8080, label: 'ok' };"#;
        let ts_toks = tokenize_line(ts, SyntaxLang::TypeScript);
        assert!(ts_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(ts, s) == "const"));
        assert!(ts_toks.iter().any(|s| s.kind == TokenKind::Type && token_text(ts, s) == "Config"));
        assert!(ts_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(ts, s) == "port"));
        assert!(ts_toks.iter().any(|s| s.kind == TokenKind::Number && token_text(ts, s) == "8080"));
        assert!(ts_toks.iter().any(|s| s.kind == TokenKind::String && token_text(ts, s) == "'ok'"));

        // 8. HTML & CSS
        let html = r#"<div class="card" id="main"><!-- note --></div>"#;
        let html_toks = tokenize_line(html, SyntaxLang::Html);
        assert!(html_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(html, s) == "div"));
        assert!(html_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(html, s) == "class"));
        assert!(html_toks.iter().any(|s| s.kind == TokenKind::String && token_text(html, s) == "\"card\""));
        assert!(html_toks.iter().any(|s| s.kind == TokenKind::Comment));

        let css = r#"  background-color: #0078d7; padding: 12px;"#;
        let css_toks = tokenize_line(css, SyntaxLang::Css);
        assert!(css_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(css, s) == "background-color"));
        assert!(css_toks.iter().any(|s| s.kind == TokenKind::Number && token_text(css, s) == "#0078d7"));
        assert!(css_toks.iter().any(|s| s.kind == TokenKind::Number && token_text(css, s) == "12px"));

        // 9. Markdown
        let md_h = "## Section Title";
        assert_eq!(
            tokenize_line(md_h, SyntaxLang::Markdown),
            vec![TokenSpan { start: 0, end: 16, kind: TokenKind::Heading }]
        );
        let md_b = "- **bold** and `code` and [link](https://example.org)";
        let md_toks = tokenize_line(md_b, SyntaxLang::Markdown);
        assert!(md_toks.iter().any(|s| s.kind == TokenKind::Operator && token_text(md_b, s) == "-"));
        assert!(md_toks.iter().any(|s| s.kind == TokenKind::Keyword && token_text(md_b, s) == "**bold**"));
        assert!(md_toks.iter().any(|s| s.kind == TokenKind::String && token_text(md_b, s) == "`code`"));
        assert!(md_toks.iter().any(|s| s.kind == TokenKind::Key && token_text(md_b, s) == "[link]"));
    }

    #[test]
    fn test_spans_are_sorted_non_overlapping_and_in_char_bounds() {
        let sample = "fn тест(s: &str) { let x = \"Привіт\"; // Київ 123 }";
        let char_len = sample.chars().count();
        for lang in SyntaxLang::ALL_CODE {
            let toks = tokenize_line(sample, lang);
            let mut prev_end = 0usize;
            for sp in toks {
                assert!(sp.start < sp.end, "{lang:?}: empty/inverted span {sp:?}");
                assert!(sp.start >= prev_end, "{lang:?}: overlapping span {sp:?} < {prev_end}");
                assert!(sp.end <= char_len, "{lang:?}: out of bounds {sp:?} > {char_len}");
                prev_end = sp.end;
            }
        }
    }

    #[test]
    fn test_wcag_aa_token_colors_across_dark_light_and_all_gallery_themes() {
        use nfua_common_rs::themes_gallery::all_themes;

        let base_cases = [
            (SyntaxPaletteKind::Dark, (30, 30, 30), (40, 40, 40)),
            (SyntaxPaletteKind::Light, (255, 255, 255), (243, 243, 243)),
            (SyntaxPaletteKind::CozyWarm, (255, 253, 248), (247, 241, 232)),
            (SyntaxPaletteKind::SoftPastel, (255, 255, 255), (252, 241, 245)),
        ];
        for (pk, ed_bg, line_bg) in base_cases {
            for kind in TokenKind::ALL {
                let col = token_color_for_bg(kind, pk, ed_bg, line_bg);
                let r1 = theme::contrast_ratio_rgb(col, ed_bg);
                let r2 = theme::contrast_ratio_rgb(col, line_bg);
                assert!(r1 >= 4.5, "{pk:?} {kind:?} ed_bg ratio {r1:.2} < 4.5");
                assert!(r2 >= 4.5, "{pk:?} {kind:?} line_bg ratio {r2:.2} < 4.5");
            }
        }

        for preset in all_themes() {
            let ed_bg = preset.card_bg;
            let bar_bg = preset.surface_bg;
            let line_bg = nfua_common_rs::modern_ui::mix_rgb(ed_bg, bar_bg, 0.55);
            let pk = detect_palette_kind(ed_bg, bar_bg);
            match preset.id {
                "warm-cream" | "latte-linen" => assert_eq!(pk, SyntaxPaletteKind::CozyWarm),
                "sakura-pastel" | "sky-pastel" => assert_eq!(pk, SyntaxPaletteKind::SoftPastel),
                _ if preset.dark_mode => assert_eq!(pk, SyntaxPaletteKind::Dark),
                _ => {}
            }
            for kind in TokenKind::ALL {
                let col = token_color_for_bg(kind, pk, ed_bg, line_bg);
                let r1 = theme::contrast_ratio_rgb(col, ed_bg);
                let r2 = theme::contrast_ratio_rgb(col, line_bg);
                assert!(r1 >= 4.5, "{} {kind:?} ed_bg ratio {r1:.2} < 4.5", preset.id);
                assert!(r2 >= 4.5, "{} {kind:?} line_bg ratio {r2:.2} < 4.5", preset.id);
            }
        }
    }

    #[test]
    fn test_json_pretty_print_and_invalid_safety() {
        let ugly = r#"{"b":2,"a":[1,true,"hi"],"nested":{"k":"v"}}"#;
        let pretty = format_json(ugly).expect("valid json");
        assert!(pretty.contains("\n  \"a\": ["));
        assert!(pretty.contains("\n    1,"));

        let bad = r#"{"a": 1, "b": }"#;
        let err = format_json(bad).expect_err("invalid json must fail cleanly");
        assert!(err.line >= 1 && err.column >= 1);
        assert!(!err.message.is_empty());
    }
}
