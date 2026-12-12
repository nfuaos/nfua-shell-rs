//! Standard desktop icon label line-wrapping (exact 1:1 port of Python `labels.py`).
//!
//! Rules:
//! - Prefer breaking at spaces (space is removed), after `- _ ‐ – —`, before `.`,
//!   at camelCase boundaries (`lower` -> `UPPER`), or between alpha and digit runs.
//! - A soft break (hyphen/dot/camelCase/digit) is only taken if it keeps the line
//!   at least half full (`2 * i >= n`) or allows all remaining text to fit on the next line.
//! - Unselected labels get at most `max_lines` lines (last line elided with `"…"`).
//! - Selected / keyboard-focused labels (`max_lines = None`) show all lines up to `cap = 12`.

pub const ELLIPSIS: &str = "…";

pub fn soft_break_kind(chars: &[char], i: usize) -> u8 {
    if i == 0 || i >= chars.len() {
        return 0;
    }
    let a = chars[i - 1];
    let b = chars[i];
    if b == ' ' {
        return 2;
    }
    if a == ' ' {
        return 0;
    }
    if matches!(a, '-' | '_' | '\u{2010}' | '\u{2013}' | '\u{2014}')
        && !matches!(b, '-' | '_' | '\u{2010}' | '\u{2013}' | '\u{2014}' | '.' | ' ')
    {
        return 1;
    }
    if b == '.'
        && a != '.'
        && i + 1 < chars.len()
        && !matches!(chars[i + 1], '.' | ' ')
    {
        return 1;
    }
    if a.is_lowercase() && b.is_uppercase() {
        return 1;
    }
    if (a.is_alphabetic() && b.is_numeric()) || (a.is_numeric() && b.is_alphabetic()) {
        return 1;
    }
    0
}

fn slice_str(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

fn fit_chars<F: FnMut(&str) -> i32>(chars: &[char], adv: &mut F, width: i32) -> usize {
    if chars.is_empty() {
        return 0;
    }
    let full = slice_str(chars, 0, chars.len());
    if adv(&full) <= width {
        return chars.len();
    }
    let mut lo = 1usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let sub = slice_str(chars, 0, mid);
        if adv(&sub) <= width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

pub fn elide_label<F: FnMut(&str) -> i32>(text: &str, adv: &mut F, width: i32) -> String {
    if adv(text) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut n = chars.len();
    while n > 0 {
        let prefix: String = chars[..n].iter().collect();
        let trimmed = prefix.trim_end_matches([' ', '.', '-', '_']);
        let cand_base = if trimmed.is_empty() {
            prefix.as_str()
        } else {
            trimmed
        };
        let cand = format!("{cand_base}{ELLIPSIS}");
        if adv(&cand) <= width {
            return cand;
        }
        n -= 1;
    }
    ELLIPSIS.to_string()
}

pub fn wrap_label<F: FnMut(&str) -> i32>(
    text: &str,
    adv: &mut F,
    width: i32,
    max_lines: Option<usize>,
) -> Vec<String> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return vec![String::new()];
    }
    let limit = max_lines.unwrap_or(12).max(1);
    let mut lines = Vec::new();
    let mut rest = normalized.clone();

    while !rest.is_empty() {
        if adv(&rest) <= width {
            lines.push(rest);
            break;
        }
        if lines.len() == limit - 1 {
            lines.push(elide_label(&rest, adv, width));
            break;
        }
        let chars: Vec<char> = rest.chars().collect();
        let n = fit_chars(&chars, adv, width);
        let mut cut = 0usize;
        let max_i = n.min(chars.len().saturating_sub(1));
        for i in (1..=max_i).rev() {
            let kind = soft_break_kind(&chars, i);
            if kind == 2 {
                cut = i;
                break;
            }
            if kind == 1 {
                let left = slice_str(&chars, 0, i);
                if adv(&left) <= width {
                    let right = slice_str(&chars, i, chars.len());
                    if 2 * i >= n || adv(&right) <= width {
                        cut = i;
                        break;
                    }
                }
            }
        }
        if n < chars.len() && chars[n] == ' ' {
            cut = n;
        }
        if cut == 0 {
            // Avoid stranding 1–2 trailing letters of a long first word onto the next line
            // right before a space (e.g. "Frametim" / "e Bench"): on unselected multi-line
            // labels, elide the over-wide word cleanly on this line and put the next word on line 2.
            let next_space = chars[n..].iter().position(|&c| c == ' ').map(|o| n + o);
            if max_lines.is_some() && lines.len() + 1 < limit {
                if let Some(sp) = next_space {
                    if sp.saturating_sub(n) <= 2 {
                        let first_word = slice_str(&chars, 0, sp);
                        lines.push(elide_label(&first_word, adv, width));
                        rest = slice_str(&chars, sp, chars.len()).trim_start().to_string();
                        continue;
                    }
                }
            }
            cut = n.max(1);
        }
        let mut head = slice_str(&chars, 0, cut).trim_end().to_string();
        while cut > 1 && adv(&head) > width {
            cut -= 1;
            head = slice_str(&chars, 0, cut).trim_end().to_string();
        }
        if head.is_empty() {
            head = slice_str(&chars, 0, 1);
            cut = 1;
        }
        lines.push(head);
        rest = slice_str(&chars, cut, chars.len()).trim_start().to_string();
    }

    if lines.is_empty() {
        vec![normalized]
    } else {
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrap_camelcase_and_ellipsis() {
        // Fixed 10px per char width, max 140px (14 chars per line)
        let mut adv = |s: &str| (s.chars().count() as i32) * 10;
        let lines = wrap_label("VeryLongProjectReport_2026_Final.txt", &mut adv, 140, Some(2));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "VeryLong");
        assert!(lines[1].ends_with(ELLIPSIS));
        assert!(adv(&lines[1]) <= 140);
    }

    #[test]
    fn test_wrap_ukrainian_spaces_and_full_selected() {
        let mut adv = |s: &str| (s.chars().count() as i32) * 10;
        let lines = wrap_label("Нотатки є і ї ґ.txt", &mut adv, 140, Some(2));
        assert_eq!(lines, vec!["Нотатки є і ї", "ґ.txt"]);

        let full = wrap_label("VeryLongProjectReport_2026_Final.txt", &mut adv, 140, None);
        assert!(full.len() >= 3);
        assert!(!full.last().unwrap().ends_with(ELLIPSIS));
    }

    #[test]
    fn test_unselected_and_selected_share_prefix() {
        let mut adv = |s: &str| (s.chars().count() as i32) * 10;
        let u = wrap_label("Alpha Beta Gamma Delta Epsilon", &mut adv, 110, Some(2));
        let s = wrap_label("Alpha Beta Gamma Delta Epsilon", &mut adv, 110, None);
        assert_eq!(u[0], s[0]);
    }

    #[test]
    fn test_no_single_letter_orphan_before_space() {
        // 80px fits 8 chars ("Frametim"), leaving just 1 letter "e" before " Bench".
        // Unselected label must never produce "Frametim" / "e Bench".
        let mut adv = |s: &str| (s.chars().count() as i32) * 10;
        let lines = wrap_label("Frametime Bench", &mut adv, 80, Some(2));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(ELLIPSIS));
        assert_eq!(lines[1], "Bench");
    }
}
