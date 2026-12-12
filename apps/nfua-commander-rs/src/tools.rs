//! Multi-Rename Tool engine, Compare-by-Content diff engine, and Open-With app discovery
//! for NFUA Commander.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::fs_model::unique_name;

// ===========================================================================
// 1. Multi-Rename Tool Engine (Ctrl+M)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameCase {
    Unchanged,
    Lowercase,
    Uppercase,
    FirstLetterUpper,
    TitleCase,
}

impl RenameCase {
    pub fn label(self) -> &'static str {
        match self {
            RenameCase::Unchanged => "Unchanged",
            RenameCase::Lowercase => "all lowercase",
            RenameCase::Uppercase => "ALL UPPERCASE",
            RenameCase::FirstLetterUpper => "First letter upper",
            RenameCase::TitleCase => "Title Case",
        }
    }

    pub fn next(self) -> Self {
        match self {
            RenameCase::Unchanged => RenameCase::Lowercase,
            RenameCase::Lowercase => RenameCase::Uppercase,
            RenameCase::Uppercase => RenameCase::FirstLetterUpper,
            RenameCase::FirstLetterUpper => RenameCase::TitleCase,
            RenameCase::TitleCase => RenameCase::Unchanged,
        }
    }

    pub fn apply(self, s: &str) -> String {
        match self {
            RenameCase::Unchanged => s.to_string(),
            RenameCase::Lowercase => s.to_lowercase(),
            RenameCase::Uppercase => s.to_uppercase(),
            RenameCase::FirstLetterUpper => {
                let mut chars = s.chars();
                match chars.next() {
                    None => String::new(),
                    Some(first) => {
                        let mut out = first.to_uppercase().to_string();
                        out.push_str(&chars.as_str().to_lowercase());
                        out
                    }
                }
            }
            RenameCase::TitleCase => {
                let mut out = String::with_capacity(s.len());
                let mut in_word = false;
                for ch in s.chars() {
                    if ch.is_alphabetic() {
                        if !in_word {
                            out.extend(ch.to_uppercase());
                            in_word = true;
                        } else {
                            out.extend(ch.to_lowercase());
                        }
                    } else {
                        out.push(ch);
                        in_word = false;
                    }
                }
                out
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct MultiRenameItem {
    pub folder: PathBuf,
    pub old_name: String,
    pub is_dir: bool,
    pub mtime: i64,
}

#[derive(Debug, Clone)]
pub struct MultiRenameConfig {
    pub mask_name: String,
    pub mask_ext: String,
    pub search: String,
    pub replace: String,
    pub use_regex: bool,
    pub case_sensitive: bool,
    pub case_mode: RenameCase,
    pub counter_start: i64,
    pub counter_step: i64,
    pub counter_digits: usize,
}

impl Default for MultiRenameConfig {
    fn default() -> Self {
        Self {
            mask_name: "[N]".into(),
            mask_ext: "[E]".into(),
            search: String::new(),
            replace: String::new(),
            use_regex: false,
            case_sensitive: false,
            case_mode: RenameCase::Unchanged,
            counter_start: 1,
            counter_step: 1,
            counter_digits: 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MultiRenameRow {
    pub old_name: String,
    pub new_name: String,
    pub problem: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
pub struct MultiRenamePlan {
    pub rows: Vec<MultiRenameRow>,
    pub error: Option<String>,
    pub bad_count: usize,
    pub changed_count: usize,
}

/// Expand a classic dual-pane rename mask:
/// - `[N]` name, `[N1-5]` chars 1..=5, `[N3-]` from 3rd to end, `[N2,4]` 4 chars from 2nd, `[N2]` 2nd char
/// - `[E]` extension (also `[E1-2]`, `[E2-]`, `[E1,2]`, `[E1]`)
/// - `[C]` zero-padded counter
/// - `[P]` parent folder name
/// - `[Y]`, `[y]`, `[M]`, `[D]`, `[h]`, `[m]`, `[s]` and combinations like `[YMD]`, `[hms]`
pub fn expand_rename_mask(
    mask: &str,
    base: &str,
    ext: &str,
    counter: i64,
    digits: usize,
    mtime: i64,
    parent: &str,
) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = mtime as libc::time_t;
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }

    let mut out = String::with_capacity(mask.len() + base.len());
    let chars: Vec<char> = mask.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == ']' || c == '[') {
                if chars[i + 1 + rel_end] == ']' {
                    let tok: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    if let Some(rep) = eval_mask_token(&tok, base, ext, counter, digits, &tm, parent)
                    {
                        out.push_str(&rep);
                    } else {
                        out.push('[');
                        out.push_str(&tok);
                        out.push(']');
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn eval_mask_token(
    tok: &str,
    base: &str,
    ext: &str,
    counter: i64,
    digits: usize,
    tm: &libc::tm,
    parent: &str,
) -> Option<String> {
    if tok.is_empty() {
        return None;
    }
    match tok {
        "N" => return Some(base.to_string()),
        "E" => return Some(ext.to_string()),
        "P" => return Some(parent.to_string()),
        "C" => {
            let d = digits.clamp(1, 10);
            if counter < 0 {
                return Some(format!("-{:0width$}", counter.unsigned_abs(), width = d));
            }
            return Some(format!("{:0width$}", counter, width = d));
        }
        _ => {}
    }

    // Substring slice on N or E: N1-5, N3-, N2,4, N2
    if let Some(first) = tok.chars().next() {
        if first == 'N' || first == 'E' {
            let rest = &tok[1..];
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '-' || c == ',') {
                let src: Vec<char> = if first == 'N' {
                    base.chars().collect()
                } else {
                    ext.chars().collect()
                };
                if let Some((a_s, b_s)) = rest.split_once('-') {
                    if let Ok(a_1) = a_s.parse::<usize>() {
                        let a = a_1.saturating_sub(1).min(src.len());
                        if b_s.is_empty() {
                            return Some(src[a..].iter().collect());
                        } else if let Ok(b_1) = b_s.parse::<usize>() {
                            let b = b_1.min(src.len());
                            if a >= b {
                                return Some(String::new());
                            }
                            return Some(src[a..b].iter().collect());
                        }
                    }
                } else if let Some((a_s, len_s)) = rest.split_once(',') {
                    if let (Ok(a_1), Ok(len)) = (a_s.parse::<usize>(), len_s.parse::<usize>()) {
                        let a = a_1.saturating_sub(1).min(src.len());
                        let b = a.saturating_add(len).min(src.len());
                        return Some(src[a..b].iter().collect());
                    }
                } else if let Ok(a_1) = rest.parse::<usize>() {
                    let a = a_1.saturating_sub(1);
                    return Some(src.get(a).map(|c| c.to_string()).unwrap_or_default());
                }
            }
        }
    }

    // Date/time tokens: Y, y, M, D, h, m, s
    if tok.chars().all(|c| matches!(c, 'Y' | 'y' | 'M' | 'D' | 'h' | 'm' | 's')) {
        let mut s = String::new();
        for c in tok.chars() {
            match c {
                'Y' => s.push_str(&format!("{:04}", tm.tm_year + 1900)),
                'y' => s.push_str(&format!("{:02}", (tm.tm_year + 1900).rem_euclid(100))),
                'M' => s.push_str(&format!("{:02}", tm.tm_mon + 1)),
                'D' => s.push_str(&format!("{:02}", tm.tm_mday)),
                'h' => s.push_str(&format!("{:02}", tm.tm_hour)),
                'm' => s.push_str(&format!("{:02}", tm.tm_min)),
                's' => s.push_str(&format!("{:02}", tm.tm_sec)),
                _ => {}
            }
        }
        return Some(s);
    }

    None
}

/// Expand common shorthand escapes (`\d`, `\w`, `\s`, `\D`, `\W`, `\S`) into POSIX ERE classes.
fn preprocess_ere_pattern(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len() + 16);
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    let mut in_bracket = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let nxt = chars[i + 1];
            if !in_bracket {
                match nxt {
                    'd' => {
                        out.push_str("[0-9]");
                        i += 2;
                        continue;
                    }
                    'D' => {
                        out.push_str("[^0-9]");
                        i += 2;
                        continue;
                    }
                    'w' => {
                        out.push_str("[A-Za-z0-9_]");
                        i += 2;
                        continue;
                    }
                    'W' => {
                        out.push_str("[^A-Za-z0-9_]");
                        i += 2;
                        continue;
                    }
                    's' => {
                        out.push_str("[ \t\r\n]");
                        i += 2;
                        continue;
                    }
                    'S' => {
                        out.push_str("[^ \t\r\n]");
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            out.push('\\');
            out.push(nxt);
            i += 2;
            continue;
        }
        if c == '[' && !in_bracket {
            in_bracket = true;
        } else if c == ']' && in_bracket {
            in_bracket = false;
        }
        out.push(c);
        i += 1;
    }
    out
}

struct CompiledRegex {
    inner: libc::regex_t,
}

fn ensure_utf8_ctype_locale() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe {
        libc::setlocale(libc::LC_CTYPE, c"C.UTF-8".as_ptr());
    });
}

fn snap_char_floor(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn snap_char_ceil(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

impl CompiledRegex {
    fn compile(pattern: &str, case_sensitive: bool) -> Result<Self, String> {
        ensure_utf8_ctype_locale();
        let ere = preprocess_ere_pattern(pattern);
        let cpat = CString::new(ere).map_err(|_| "Pattern contains NUL byte".to_string())?;
        let mut inner: libc::regex_t = unsafe { std::mem::zeroed() };
        let mut flags = libc::REG_EXTENDED;
        if !case_sensitive {
            flags |= libc::REG_ICASE;
        }
        let rc = unsafe { libc::regcomp(&mut inner, cpat.as_ptr(), flags) };
        if rc != 0 {
            let mut buf = [0u8; 256];
            unsafe {
                libc::regerror(rc, &inner, buf.as_mut_ptr() as *mut libc::c_char, buf.len());
            }
            let msg = unsafe { CStr::from_ptr(buf.as_ptr() as *const libc::c_char) }
                .to_string_lossy()
                .into_owned();
            return Err(msg);
        }
        Ok(Self { inner })
    }

    fn replace_all(&self, input: &str, repl: &str) -> String {
        if input.contains('\0') {
            return input.to_string();
        }
        let mut out = String::with_capacity(input.len());
        let mut pos = 0usize;
        let bytes = input.as_bytes();
        while pos <= bytes.len() {
            let slice = &input[pos..];
            let Ok(cslice) = CString::new(slice) else {
                out.push_str(slice);
                break;
            };
            let mut matches: [libc::regmatch_t; 10] = [libc::regmatch_t { rm_so: -1, rm_eo: -1 }; 10];
            let eflags = if pos > 0 { libc::REG_NOTBOL } else { 0 };
            let rc = unsafe {
                libc::regexec(
                    &self.inner,
                    cslice.as_ptr(),
                    matches.len(),
                    matches.as_mut_ptr(),
                    eflags,
                )
            };
            if rc != 0 {
                out.push_str(slice);
                break;
            }
            let raw_so = matches[0].rm_so.max(0) as usize;
            let raw_eo = matches[0].rm_eo.max(0) as usize;
            let so = snap_char_floor(slice, raw_so);
            let eo = snap_char_ceil(slice, raw_eo).max(so);
            out.push_str(&slice[..so]);

            // Expand $0..$9 and \0..\9 backreferences in replacement string
            let rchars: Vec<char> = repl.chars().collect();
            let mut ri = 0;
            while ri < rchars.len() {
                if (rchars[ri] == '$' || rchars[ri] == '\\') && ri + 1 < rchars.len() {
                    let nxt = rchars[ri + 1];
                    if let Some(d) = nxt.to_digit(10) {
                        let gi = d as usize;
                        if gi < matches.len() && matches[gi].rm_so >= 0 && matches[gi].rm_eo >= matches[gi].rm_so {
                            let gs = snap_char_floor(slice, matches[gi].rm_so as usize);
                            let ge = snap_char_ceil(slice, matches[gi].rm_eo as usize).max(gs);
                            if ge <= slice.len() {
                                out.push_str(&slice[gs..ge]);
                            }
                        }
                        ri += 2;
                        continue;
                    }
                    if rchars[ri] == '\\' && nxt == '\\' {
                        out.push('\\');
                        ri += 2;
                        continue;
                    }
                }
                out.push(rchars[ri]);
                ri += 1;
            }

            if eo == so {
                // Zero-width match: advance one char to prevent infinite loop
                if let Some(ch) = slice[eo..].chars().next() {
                    out.push(ch);
                    pos += eo + ch.len_utf8();
                } else {
                    break;
                }
            } else {
                pos += eo;
            }
        }
        out
    }
}

impl Drop for CompiledRegex {
    fn drop(&mut self) {
        unsafe {
            libc::regfree(&mut self.inner);
        }
    }
}

fn replace_plain(haystack: &str, needle: &str, repl: &str, case_sensitive: bool) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    if case_sensitive {
        return haystack.replace(needle, repl);
    }
    let h_chars: Vec<char> = haystack.chars().collect();
    let n_low: Vec<char> = needle.to_lowercase().chars().collect();
    if n_low.is_empty() {
        return haystack.to_string();
    }
    let h_low: Vec<char> = h_chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while i < h_chars.len() {
        if i + n_low.len() <= h_low.len() && h_low[i..i + n_low.len()] == n_low[..] {
            out.push_str(repl);
            i += n_low.len();
        } else {
            out.push(h_chars[i]);
            i += 1;
        }
    }
    out
}

pub fn compute_multi_rename(items: &[MultiRenameItem], cfg: &MultiRenameConfig) -> MultiRenamePlan {
    let mut error: Option<String> = None;
    let compiled_re = if cfg.use_regex && !cfg.search.is_empty() {
        match CompiledRegex::compile(&cfg.search, cfg.case_sensitive) {
            Ok(r) => Some(r),
            Err(e) => {
                error = Some(format!("Search expression: {e}"));
                None
            }
        }
    } else {
        None
    };

    let mut counter = cfg.counter_start;
    let step = cfg.counter_step.max(1);
    let digits = cfg.counter_digits.clamp(1, 10);

    let mut new_names: Vec<String> = Vec::with_capacity(items.len());
    for it in items {
        let (base, ext) = if it.is_dir {
            (it.old_name.as_str(), "")
        } else if let Some((b, e)) = it.old_name.rsplit_once('.') {
            if !b.is_empty() {
                (b, e)
            } else {
                (it.old_name.as_str(), "")
            }
        } else {
            (it.old_name.as_str(), "")
        };
        let parent = it
            .folder
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        let mut n = expand_rename_mask(&cfg.mask_name, base, ext, counter, digits, it.mtime, &parent);
        let x = expand_rename_mask(&cfg.mask_ext, base, ext, counter, digits, it.mtime, &parent);
        n = cfg.case_mode.apply(&n);
        let mut new = if !x.is_empty() && !it.is_dir {
            format!("{n}.{x}")
        } else {
            n
        };

        if !cfg.search.is_empty() {
            if cfg.use_regex {
                if let Some(ref re) = compiled_re {
                    new = re.replace_all(&new, &cfg.replace);
                }
            } else {
                new = replace_plain(&new, &cfg.search, &cfg.replace, cfg.case_sensitive);
            }
        }
        new_names.push(new);
        counter = counter.saturating_add(step);
    }

    // Collision & validity detection (1:1 with twincmd.py:4327-4355)
    let mut taken: HashMap<(&Path, &str), usize> = HashMap::new();
    let mut olds: HashSet<(&Path, &str)> = HashSet::new();
    for (it, new) in items.iter().zip(new_names.iter()) {
        *taken.entry((it.folder.as_path(), new.as_str())).or_insert(0) += 1;
        olds.insert((it.folder.as_path(), it.old_name.as_str()));
    }

    let mut rows = Vec::with_capacity(items.len());
    let mut bad_count = 0usize;
    let mut changed_count = 0usize;
    for (it, new) in items.iter().zip(new_names.iter()) {
        let problem = if new.is_empty() || new.contains('/') || new == "." || new == ".." {
            Some("not a valid name".to_string())
        } else if taken.get(&(it.folder.as_path(), new.as_str())).copied().unwrap_or(0) > 1 {
            Some("same name twice".to_string())
        } else if *new != it.old_name
            && !olds.contains(&(it.folder.as_path(), new.as_str()))
            && fs::symlink_metadata(it.folder.join(new)).is_ok()
        {
            Some("already exists".to_string())
        } else {
            None
        };

        let changed = problem.is_none() && *new != it.old_name;
        if problem.is_some() {
            bad_count += 1;
        } else if changed {
            changed_count += 1;
        }
        rows.push(MultiRenameRow {
            old_name: it.old_name.clone(),
            new_name: new.clone(),
            problem,
            changed,
        });
    }

    MultiRenamePlan {
        rows,
        error,
        bad_count,
        changed_count,
    }
}

/// Safely execute batch renames `[(old_path, new_path)]`, handling chains (`a->b, b->c`) and
/// closed cycles (`a->b, b->a`) via temporary parking. Returns `(renamed_pairs, error_messages)`.
pub fn rename_many(jobs: &[(PathBuf, PathBuf)]) -> (Vec<(PathBuf, PathBuf)>, Vec<String>) {
    use std::os::unix::fs::MetadataExt;
    let mut pending: Vec<(PathBuf, PathBuf)> = jobs
        .iter()
        .filter(|(a, b)| a != b)
        .cloned()
        .collect();
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut temps: HashSet<PathBuf> = HashSet::new();

    while !pending.is_empty() {
        let mut progress = false;
        let sources: HashSet<PathBuf> = pending.iter().map(|(a, _)| a.clone()).collect();
        let mut rest: Vec<(PathBuf, PathBuf)> = Vec::new();

        for (a, b) in pending {
            let same_file = match (fs::symlink_metadata(&a), fs::symlink_metadata(&b)) {
                (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
                _ => false,
            };
            if fs::symlink_metadata(&b).is_ok() && !same_file {
                if sources.contains(&b) {
                    rest.push((a, b));
                } else {
                    let bname = b
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| b.display().to_string());
                    errors.push(format!("{}: {bname} already exists", a.display()));
                    progress = true;
                }
                continue;
            }
            match fs::rename(&a, &b) {
                Ok(()) => done.push((a, b)),
                Err(e) => errors.push(format!("{}: {e}", a.display())),
            }
            progress = true;
        }

        if !rest.is_empty() && !progress {
            let (a, b) = rest[0].clone();
            let mut park_cand = a.clone();
            let mut os = park_cand.into_os_string();
            os.push(".renaming");
            park_cand = PathBuf::from(os);
            let tmp = unique_name(&park_cand);
            match fs::rename(&a, &tmp) {
                Ok(()) => {
                    rest[0] = (tmp.clone(), b);
                    done.push((a, tmp.clone()));
                    temps.insert(tmp);
                }
                Err(e) => {
                    errors.push(format!("{}: {e}", a.display()));
                    rest.remove(0);
                }
            }
        }
        pending = rest;
    }

    // Collapse a -> tmp -> b into a -> b
    let mut final_done: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut via: HashMap<PathBuf, PathBuf> = HashMap::new();
    for (a, b) in done {
        if temps.contains(&b) {
            via.insert(b, a);
        } else {
            let orig = via.remove(&a).unwrap_or(a);
            final_done.push((orig, b));
        }
    }
    (final_done, errors)
}

// ===========================================================================
// 2. Compare by Content Engine (Ctrl+Shift+F2)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Equal,
    Added,
    Removed,
    Changed,
    Hunk,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideBySideRow {
    pub kind: DiffKind,
    pub left_no: Option<usize>,
    pub left_text: String,
    pub right_no: Option<usize>,
    pub right_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedRow {
    pub kind: DiffKind,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct CompareReport {
    pub path_a: PathBuf,
    pub path_b: PathBuf,
    pub summary: String,
    pub identical: bool,
    pub side_by_side: Vec<SideBySideRow>,
    pub unified: Vec<UnifiedRow>,
    /// Start row indices of each contiguous differing hunk in `side_by_side`.
    pub diff_blocks_sbs: Vec<usize>,
    /// Start row indices of each contiguous differing hunk in `unified`.
    pub diff_blocks_uni: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditOp {
    Equal(usize, usize),
    Remove(usize),
    Add(usize),
}

/// Compute line-by-line edit script with common prefix/suffix trimming + Myers O(ND) diff.
fn diff_lines_ops(a: &[&str], b: &[&str]) -> Vec<EditOp> {
    let mut prefix = 0usize;
    let min_len = a.len().min(b.len());
    while prefix < min_len && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (min_len - prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(a.len() + b.len());
    for i in 0..prefix {
        ops.push(EditOp::Equal(i, i));
    }

    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];

    if !mid_a.is_empty() || !mid_b.is_empty() {
        let mid_ops = myers_diff(mid_a, mid_b, prefix, prefix);
        ops.extend(mid_ops);
    }

    for k in 0..suffix {
        ops.push(EditOp::Equal(
            a.len() - suffix + k,
            b.len() - suffix + k,
        ));
    }
    ops
}

fn myers_diff(a: &[&str], b: &[&str], off_a: usize, off_b: usize) -> Vec<EditOp> {
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return (0..m).map(|j| EditOp::Add(off_b + j)).collect();
    }
    if m == 0 {
        return (0..n).map(|i| EditOp::Remove(off_a + i)).collect();
    }
    let max_d = (n + m).min(4096);
    let offset = max_d as isize;
    let mut v = vec![0isize; 2 * max_d + 1];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found_d: Option<usize> = None;

    'outer: for d in 0..=max_d {
        trace.push(v.clone());
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while (x as usize) < n && (y as usize) < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if (x as usize) >= n && (y as usize) >= m {
                found_d = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }

    let Some(end_d) = found_d else {
        // Edit distance exceeded bound: emit clean Remove-all + Add-all block
        let mut fallback = Vec::with_capacity(n + m);
        for i in 0..n {
            fallback.push(EditOp::Remove(off_a + i));
        }
        for j in 0..m {
            fallback.push(EditOp::Add(off_b + j));
        }
        return fallback;
    };

    let mut rev_ops = Vec::new();
    let mut x = n as isize;
    let mut y = m as isize;
    for d in (1..=end_d).rev() {
        let prev = &trace[d];
        let k = x - y;
        let d_i = d as isize;
        let prev_k = if k == -d_i
            || (k != d_i && prev[(k - 1 + offset) as usize] < prev[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = prev[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal(off_a + x as usize, off_b + y as usize));
        }
        if x == prev_x {
            y -= 1;
            rev_ops.push(EditOp::Add(off_b + y as usize));
        } else {
            x -= 1;
            rev_ops.push(EditOp::Remove(off_a + x as usize));
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev_ops.push(EditOp::Equal(off_a + x as usize, off_b + y as usize));
    }
    rev_ops.reverse();
    rev_ops
}

/// Build side-by-side and unified diff views from two slices of lines.
pub fn diff_text_lines(
    path_a: &Path,
    path_b: &Path,
    lines_a: &[String],
    lines_b: &[String],
) -> CompareReport {
    let refs_a: Vec<&str> = lines_a.iter().map(String::as_str).collect();
    let refs_b: Vec<&str> = lines_b.iter().map(String::as_str).collect();
    let ops = diff_lines_ops(&refs_a, &refs_b);

    let mut side_by_side = Vec::new();
    let mut diff_blocks_sbs = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut changed = 0usize;

    let mut i = 0;
    while i < ops.len() {
        match ops[i] {
            EditOp::Equal(ai, bi) => {
                side_by_side.push(SideBySideRow {
                    kind: DiffKind::Equal,
                    left_no: Some(ai + 1),
                    left_text: lines_a[ai].clone(),
                    right_no: Some(bi + 1),
                    right_text: lines_b[bi].clone(),
                });
                i += 1;
            }
            EditOp::Remove(_) | EditOp::Add(_) => {
                diff_blocks_sbs.push(side_by_side.len());
                let mut rems = Vec::new();
                let mut adds = Vec::new();
                while i < ops.len() {
                    match ops[i] {
                        EditOp::Remove(ai) => {
                            rems.push(ai);
                            i += 1;
                        }
                        EditOp::Add(bi) => {
                            adds.push(bi);
                            i += 1;
                        }
                        EditOp::Equal(_, _) => break,
                    }
                }
                let paired = rems.len().min(adds.len());
                for k in 0..paired {
                    changed += 1;
                    side_by_side.push(SideBySideRow {
                        kind: DiffKind::Changed,
                        left_no: Some(rems[k] + 1),
                        left_text: lines_a[rems[k]].clone(),
                        right_no: Some(adds[k] + 1),
                        right_text: lines_b[adds[k]].clone(),
                    });
                }
                for &ai in &rems[paired..] {
                    removed += 1;
                    side_by_side.push(SideBySideRow {
                        kind: DiffKind::Removed,
                        left_no: Some(ai + 1),
                        left_text: lines_a[ai].clone(),
                        right_no: None,
                        right_text: String::new(),
                    });
                }
                for &bi in &adds[paired..] {
                    added += 1;
                    side_by_side.push(SideBySideRow {
                        kind: DiffKind::Added,
                        left_no: None,
                        left_text: String::new(),
                        right_no: Some(bi + 1),
                        right_text: lines_b[bi].clone(),
                    });
                }
            }
        }
    }

    // Build unified diff with 3 lines of context around hunks
    let mut unified = Vec::new();
    let mut diff_blocks_uni = Vec::new();
    let mut has_diff = false;
    for op in &ops {
        if !matches!(op, EditOp::Equal(_, _)) {
            has_diff = true;
            break;
        }
    }
    if has_diff {
        unified.push(UnifiedRow {
            kind: DiffKind::Hunk,
            text: format!("--- {}", path_a.display()),
        });
        unified.push(UnifiedRow {
            kind: DiffKind::Hunk,
            text: format!("+++ {}", path_b.display()),
        });

        let ctx = 3usize;
        let is_chg: Vec<bool> = ops.iter().map(|o| !matches!(o, EditOp::Equal(_, _))).collect();
        let mut idx = 0;
        while idx < ops.len() {
            if !is_chg[idx] {
                idx += 1;
                continue;
            }
            let h_start = idx.saturating_sub(ctx);
            let mut h_end = idx;
            while h_end < ops.len() {
                if is_chg[h_end] {
                    h_end += 1;
                } else {
                    // Look ahead up to 2*ctx for another change to merge into the same hunk
                    let next_chg = (h_end..ops.len().min(h_end + 2 * ctx + 1)).find(|&k| is_chg[k]);
                    if let Some(nc) = next_chg {
                        h_end = nc + 1;
                    } else {
                        h_end = (h_end + ctx).min(ops.len());
                        break;
                    }
                }
            }
            let mut a_start = None;
            let mut b_start = None;
            let mut a_cnt = 0usize;
            let mut b_cnt = 0usize;
            for op in &ops[h_start..h_end] {
                match *op {
                    EditOp::Equal(ai, bi) => {
                        a_start.get_or_insert(ai + 1);
                        b_start.get_or_insert(bi + 1);
                        a_cnt += 1;
                        b_cnt += 1;
                    }
                    EditOp::Remove(ai) => {
                        a_start.get_or_insert(ai + 1);
                        a_cnt += 1;
                    }
                    EditOp::Add(bi) => {
                        b_start.get_or_insert(bi + 1);
                        b_cnt += 1;
                    }
                }
            }
            diff_blocks_uni.push(unified.len());
            unified.push(UnifiedRow {
                kind: DiffKind::Hunk,
                text: format!(
                    "@@ -{},{} +{},{} @@",
                    a_start.unwrap_or(0),
                    a_cnt,
                    b_start.unwrap_or(0),
                    b_cnt
                ),
            });
            for op in &ops[h_start..h_end] {
                match *op {
                    EditOp::Equal(ai, _) => unified.push(UnifiedRow {
                        kind: DiffKind::Equal,
                        text: format!(" {}", lines_a[ai]),
                    }),
                    EditOp::Remove(ai) => unified.push(UnifiedRow {
                        kind: DiffKind::Removed,
                        text: format!("-{}", lines_a[ai]),
                    }),
                    EditOp::Add(bi) => unified.push(UnifiedRow {
                        kind: DiffKind::Added,
                        text: format!("+{}", lines_b[bi]),
                    }),
                }
            }
            idx = h_end;
        }
    }

    let summary = if !has_diff {
        "The text is the same; the files differ only in line endings.".to_string()
    } else {
        let mut parts = Vec::new();
        if changed > 0 {
            parts.push(format!("{changed} changed"));
        }
        if added > 0 {
            parts.push(format!("{added} added"));
        }
        if removed > 0 {
            parts.push(format!("{removed} removed"));
        }
        format!(
            "The files differ: {} ({} hunk(s)).",
            parts.join(", "),
            diff_blocks_sbs.len()
        )
    };

    CompareReport {
        path_a: path_a.to_path_buf(),
        path_b: path_b.to_path_buf(),
        summary,
        identical: !has_diff,
        side_by_side,
        unified,
        diff_blocks_sbs,
        diff_blocks_uni,
    }
}

fn open_regular_nonblocking(path: &Path) -> Result<(fs::File, fs::Metadata), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let md = file
        .metadata()
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if !md.is_file() {
        return Err(format!(
            "Cannot compare {}: not a regular file (FIFO, device, or directory)",
            path.display()
        ));
    }
    Ok((file, md))
}

/// Compare two files on disk by content (text line-by-line diff or binary first-byte diff).
pub fn compare_files_by_content(path_a: &Path, path_b: &Path) -> Result<CompareReport, String> {
    const TEXT_LIMIT: u64 = 8 * 1024 * 1024;
    let (mut fa, ma) = open_regular_nonblocking(path_a)?;
    let (mut fb, mb) = open_regular_nonblocking(path_b)?;
    let sa = ma.len();
    let sb = mb.len();

    if sa <= TEXT_LIMIT && sb <= TEXT_LIMIT {
        let mut da = Vec::with_capacity(sa as usize);
        let mut db = Vec::with_capacity(sb as usize);
        (&mut fa)
            .take(TEXT_LIMIT + 1)
            .read_to_end(&mut da)
            .map_err(|e| format!("Cannot read {}: {e}", path_a.display()))?;
        (&mut fb)
            .take(TEXT_LIMIT + 1)
            .read_to_end(&mut db)
            .map_err(|e| format!("Cannot read {}: {e}", path_b.display()))?;
        if da.len() as u64 <= TEXT_LIMIT && db.len() as u64 <= TEXT_LIMIT {
            if da == db {
                return Ok(CompareReport {
                    path_a: path_a.to_path_buf(),
                    path_b: path_b.to_path_buf(),
                    summary: "The two files are identical.".into(),
                    identical: true,
                    side_by_side: Vec::new(),
                    unified: Vec::new(),
                    diff_blocks_sbs: Vec::new(),
                    diff_blocks_uni: Vec::new(),
                });
            }
            let bin_a = da.iter().take(8192).any(|&b| b == 0);
            let bin_b = db.iter().take(8192).any(|&b| b == 0);
            if !bin_a && !bin_b {
                let ta = String::from_utf8_lossy(&da);
                let tb = String::from_utf8_lossy(&db);
                let la: Vec<String> = ta.lines().map(|l| l.replace('\t', "    ")).collect();
                let lb: Vec<String> = tb.lines().map(|l| l.replace('\t', "    ")).collect();
                if la.len() + lb.len() <= 60_000 {
                    return Ok(diff_text_lines(path_a, path_b, &la, &lb));
                }
            }
            // Reopen/rewind not needed if identical check didn't return, seek back for binary streaming
        }
        use std::io::Seek;
        let _ = fa.seek(std::io::SeekFrom::Start(0));
        let _ = fb.seek(std::io::SeekFrom::Start(0));
    }

    // Streaming binary comparison (using already-opened regular-file descriptors)
    let mut buf_a = vec![0u8; 256 * 1024];
    let mut buf_b = vec![0u8; 256 * 1024];
    let mut off: u64 = 0;
    loop {
        let na = fa.read(&mut buf_a).map_err(|e| e.to_string())?;
        let nb = fb.read(&mut buf_b).map_err(|e| e.to_string())?;
        let ca = &buf_a[..na];
        let cb = &buf_b[..nb];
        if ca != cb {
            let diff_i = ca
                .iter()
                .zip(cb.iter())
                .position(|(x, y)| x != y)
                .unwrap_or_else(|| na.min(nb));
            return Ok(CompareReport {
                path_a: path_a.to_path_buf(),
                path_b: path_b.to_path_buf(),
                summary: format!(
                    "The files differ (binary). First difference at byte {}; sizes {} and {} bytes.",
                    off + diff_i as u64,
                    sa,
                    sb
                ),
                identical: false,
                side_by_side: Vec::new(),
                unified: Vec::new(),
                diff_blocks_sbs: Vec::new(),
                diff_blocks_uni: Vec::new(),
            });
        }
        if na == 0 {
            return Ok(CompareReport {
                path_a: path_a.to_path_buf(),
                path_b: path_b.to_path_buf(),
                summary: "The two files are identical.".into(),
                identical: true,
                side_by_side: Vec::new(),
                unified: Vec::new(),
                diff_blocks_sbs: Vec::new(),
                diff_blocks_uni: Vec::new(),
            });
        }
        off += na as u64;
    }
}

// ===========================================================================
// 3. Open With — Desktop Application Discovery
// ===========================================================================

#[derive(Debug, Clone)]
pub struct DesktopAppEntry {
    pub name: String,
    pub exec: String,
    pub comment: String,
}

/// Discover installed GUI applications from standard XDG `.desktop` directories
/// for the `Open with...` picker, prioritizing apps that accept file arguments.
pub fn discover_open_with_apps() -> Vec<DesktopAppEntry> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else { continue };
            let mut in_main = false;
            let mut name = String::new();
            let mut exec = String::new();
            let mut comment = String::new();
            let mut nodisplay = false;
            let mut hidden = false;
            let mut is_app = false;
            for line in raw.lines() {
                let l = line.trim();
                if l.starts_with('[') && l.ends_with(']') {
                    in_main = l == "[Desktop Entry]";
                    continue;
                }
                if !in_main {
                    continue;
                }
                if let Some((k, v)) = l.split_once('=') {
                    match k.trim() {
                        "Type" => is_app = v.trim() == "Application",
                        "Name" if name.is_empty() => name = v.trim().to_string(),
                        "Exec" if exec.is_empty() => exec = v.trim().to_string(),
                        "Comment" if comment.is_empty() => comment = v.trim().to_string(),
                        "NoDisplay" => nodisplay = v.trim().eq_ignore_ascii_case("true"),
                        "Hidden" => hidden = v.trim().eq_ignore_ascii_case("true"),
                        _ => {}
                    }
                }
            }
            if !is_app || nodisplay || hidden || name.is_empty() || exec.is_empty() {
                continue;
            }
            let low_exec = exec.to_ascii_lowercase();
            if low_exec.contains("nfua-commander") || low_exec.contains("twincmd") {
                continue;
            }
            if !seen_names.insert(name.to_ascii_lowercase()) {
                continue;
            }
            out.push(DesktopAppEntry { name, exec, comment });
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

/// Expand a `.desktop` `Exec=` template with a file path into an argv list.
pub fn expand_desktop_exec(exec: &str, file_path: &Path) -> Vec<String> {
    let words = crate::fs_model::split_shell_words(exec);
    let path_s = file_path.display().to_string();
    let mut out = Vec::with_capacity(words.len() + 1);
    let mut substituted = false;
    for w in words {
        match w.as_str() {
            "%f" | "%F" | "%u" | "%U" => {
                out.push(path_s.clone());
                substituted = true;
            }
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            other => {
                if other.contains("%f") || other.contains("%u") {
                    let mut expanded = String::with_capacity(other.len() + path_s.len());
                    let mut idx = 0usize;
                    let b = other.as_bytes();
                    while idx < b.len() {
                        if b[idx] == b'%' && idx + 1 < b.len() && (b[idx + 1] == b'f' || b[idx + 1] == b'u') {
                            expanded.push_str(&path_s);
                            idx += 2;
                            continue;
                        }
                        let ch = other[idx..].chars().next().unwrap();
                        expanded.push(ch);
                        idx += ch.len_utf8();
                    }
                    out.push(expanded);
                    substituted = true;
                } else {
                    out.push(other.to_string());
                }
            }
        }
    }
    if !substituted && !out.is_empty() {
        out.push(path_s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn mk_tmp(tag: &str) -> PathBuf {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("nfua-cmd-toolstest-{tag}-{}-{ts}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_multi_rename_mask_case_search_replace_and_collisions() {
        let tmp = mk_tmp("mren");
        fs::write(tmp.join("existing.txt"), "x").unwrap();

        let items = vec![
            MultiRenameItem {
                folder: tmp.clone(),
                old_name: "photo_alpha.JPG".into(),
                is_dir: false,
                mtime: 1_700_000_000,
            },
            MultiRenameItem {
                folder: tmp.clone(),
                old_name: "photo_beta.JPG".into(),
                is_dir: false,
                mtime: 1_700_000_000,
            },
        ];

        // 1. Mask [N1-5] + [C] + [E] + lowercase + search/replace
        let cfg = MultiRenameConfig {
            mask_name: "[N1-5]_[C]".into(),
            mask_ext: "[E]".into(),
            search: "JPG".into(),
            replace: "jpg".into(),
            use_regex: false,
            case_sensitive: false,
            case_mode: RenameCase::Uppercase,
            counter_start: 10,
            counter_step: 5,
            counter_digits: 3,
        };
        let plan = compute_multi_rename(&items, &cfg);
        assert!(plan.error.is_none());
        assert_eq!(plan.bad_count, 0);
        assert_eq!(plan.changed_count, 2);
        assert_eq!(plan.rows[0].new_name, "PHOTO_010.jpg");
        assert_eq!(plan.rows[1].new_name, "PHOTO_015.jpg");

        // 2. Regex search & replace with capture group + Title Case
        let cfg_re = MultiRenameConfig {
            mask_name: "[N]".into(),
            mask_ext: "[E]".into(),
            search: r"([A-Za-z]+)_([A-Za-z]+)".into(),
            replace: "$2-$1".into(),
            use_regex: true,
            case_sensitive: false,
            case_mode: RenameCase::TitleCase,
            counter_start: 1,
            counter_step: 1,
            counter_digits: 1,
        };
        let plan_re = compute_multi_rename(&items, &cfg_re);
        assert!(plan_re.error.is_none(), "regex err: {:?}", plan_re.error);
        assert_eq!(plan_re.rows[0].new_name, "Alpha-Photo.JPG");
        assert_eq!(plan_re.rows[1].new_name, "Beta-Photo.JPG");

        // 3. Collision detection: duplicate new names
        let cfg_dup = MultiRenameConfig {
            mask_name: "same".into(),
            mask_ext: "txt".into(),
            ..Default::default()
        };
        let plan_dup = compute_multi_rename(&items, &cfg_dup);
        assert_eq!(plan_dup.bad_count, 2);
        assert_eq!(plan_dup.rows[0].problem.as_deref(), Some("same name twice"));

        // 4. Collision detection: already exists on disk
        let cfg_ex = MultiRenameConfig {
            mask_name: "existing".into(),
            mask_ext: "txt".into(),
            ..Default::default()
        };
        let plan_ex = compute_multi_rename(&items[..1], &cfg_ex);
        assert_eq!(plan_ex.bad_count, 1);
        assert_eq!(plan_ex.rows[0].problem.as_deref(), Some("already exists"));

        // 5. Safe cycle rename (a -> b, b -> a) + undo
        let fa = tmp.join("a.txt");
        let fb = tmp.join("b.txt");
        fs::write(&fa, "AAA").unwrap();
        fs::write(&fb, "BBB").unwrap();
        let (done, errs) = rename_many(&[(fa.clone(), fb.clone()), (fb.clone(), fa.clone())]);
        assert!(errs.is_empty());
        assert_eq!(done.len(), 2);
        assert_eq!(fs::read_to_string(&fa).unwrap(), "BBB");
        assert_eq!(fs::read_to_string(&fb).unwrap(), "AAA");
        let undo_jobs: Vec<(PathBuf, PathBuf)> = done.into_iter().map(|(a, b)| (b, a)).collect();
        let (_, uerrs) = rename_many(&undo_jobs);
        assert!(uerrs.is_empty());
        assert_eq!(fs::read_to_string(&fa).unwrap(), "AAA");
        assert_eq!(fs::read_to_string(&fb).unwrap(), "BBB");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_compare_by_content_text_and_binary() {
        let tmp = mk_tmp("cmp");
        let a = tmp.join("left.txt");
        let b = tmp.join("right.txt");
        fs::write(&a, "line1\nold line\nline3\nonly left\n").unwrap();
        fs::write(&b, "line1\nnew line\nline3\nonly right1\nonly right2\n").unwrap();

        let rep = compare_files_by_content(&a, &b).unwrap();
        assert!(!rep.identical);
        assert!(!rep.diff_blocks_sbs.is_empty());
        assert!(!rep.diff_blocks_uni.is_empty());
        assert!(rep.side_by_side.iter().any(|r| r.kind == DiffKind::Changed && r.left_text == "old line" && r.right_text == "new line"));
        assert!(rep.side_by_side.iter().any(|r| r.kind == DiffKind::Added && r.right_text == "only right2"));
        assert!(rep.unified.iter().any(|r| r.kind == DiffKind::Removed && r.text == "-old line"));
        assert!(rep.unified.iter().any(|r| r.kind == DiffKind::Added && r.text == "+new line"));

        // Identical files
        let c = tmp.join("same.txt");
        fs::write(&c, "line1\nold line\nline3\nonly left\n").unwrap();
        let rep_eq = compare_files_by_content(&a, &c).unwrap();
        assert!(rep_eq.identical);
        assert!(rep_eq.summary.contains("identical"));

        // Binary diff
        let ba = tmp.join("a.bin");
        let bb = tmp.join("b.bin");
        fs::write(&ba, [0u8, 1, 2, 3, 4]).unwrap();
        fs::write(&bb, [0u8, 1, 9, 3, 4]).unwrap();
        let rep_bin = compare_files_by_content(&ba, &bb).unwrap();
        assert!(!rep_bin.identical);
        assert!(rep_bin.summary.contains("First difference at byte 2"));

        // Refuse FIFOs and special devices in compare
        assert!(compare_files_by_content(Path::new("/dev/zero"), &a).is_err());
        let fifo = tmp.join("pipe");
        let cfifo = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
        assert!(compare_files_by_content(&fifo, &a).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_batch_rename_regex_cyrillic_utf8_no_panic() {
        let tmp = mk_tmp("cyrre");
        let items = vec![
            MultiRenameItem {
                folder: tmp.clone(),
                old_name: "Привіт_світ.txt".into(),
                is_dir: false,
                mtime: 1_700_000_000,
            },
            MultiRenameItem {
                folder: tmp.clone(),
                old_name: "їжак_ґанок.txt".into(),
                is_dir: false,
                mtime: 1_700_000_000,
            },
        ];
        for pat in [".", "..", ".*", "^.", "([[:alpha:]]+)", "$", "\\w+"] {
            let cfg = MultiRenameConfig {
                mask_name: "[N]".into(),
                mask_ext: "[E]".into(),
                search: pat.into(),
                replace: "X".into(),
                use_regex: true,
                case_sensitive: false,
                ..Default::default()
            };
            let plan = compute_multi_rename(&items, &cfg);
            assert!(plan.error.is_none(), "pat={pat:?} err={:?}", plan.error);
            assert_eq!(plan.rows.len(), 2);
        }
        // Verify `.` replaces full Cyrillic characters rather than slicing mid-UTF-8
        let cfg_dot = MultiRenameConfig {
            mask_name: "[N]".into(),
            mask_ext: "[E]".into(),
            search: "^.".into(),
            replace: "Z".into(),
            use_regex: true,
            case_sensitive: true,
            ..Default::default()
        };
        let plan_dot = compute_multi_rename(&items, &cfg_dot);
        assert_eq!(plan_dot.rows[0].new_name, "Zривіт_світ.txt");
        assert_eq!(plan_dot.rows[1].new_name, "Zжак_ґанок.txt");
        let _ = fs::remove_dir_all(&tmp);
    }
}
