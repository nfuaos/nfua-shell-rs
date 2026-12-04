//! Line-preserving editor and parser for INI-style files (`.desktop` entries and configs).
//!
//! Only the changed key is touched; every other byte stays identical to the input.

use std::collections::BTreeMap;

pub const DE: &[&str] = &["Desktop Entry"];
const SHELLS: &[&str] = &["sh", "bash", "env", "dbus-send"];

pub fn header(path: &[&str]) -> String {
    format!("[{}]", path.join("]["))
}

fn split_header(line: &str) -> Option<Vec<String>> {
    let s = line.trim();
    if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
        Some(s[1..s.len() - 1].split("][").map(|p| p.to_string()).collect())
    } else {
        None
    }
}

/// Parse `{group path: {key: value}}` (last value wins, matching Python `inifile.groups`).
pub fn groups(text: &str) -> BTreeMap<Vec<String>, BTreeMap<String, String>> {
    let mut out: BTreeMap<Vec<String>, BTreeMap<String, String>> = BTreeMap::new();
    let mut cur: Option<Vec<String>> = None;
    for line in text.lines() {
        if let Some(h) = split_header(line) {
            out.entry(h.clone()).or_default();
            cur = Some(h);
            continue;
        }
        let Some(ref cur_key) = cur else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if let Some(map) = out.get_mut(cur_key) {
                map.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    out
}

pub fn get(text: &str, path: &[&str], key: &str) -> Option<String> {
    let p: Vec<String> = path.iter().map(|s| (*s).to_string()).collect();
    groups(text).get(&p).and_then(|m| m.get(key)).cloned()
}

/// Return `text` with `key` in group `path` set to `value` (`None` removes the key).
/// Keeps every other line byte-for-byte identical.
pub fn set_key(text: &str, path: &[&str], key: &str, value: Option<&str>) -> String {
    let target: Vec<String> = path.iter().map(|s| (*s).to_string()).collect();
    let mut lines: Vec<String> = split_keepends(text);
    if let Some(last) = lines.last_mut() {
        if !last.ends_with('\n') {
            last.push('\n');
        }
    }

    let mut start: Option<usize> = None;
    let mut end: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        let Some(h) = split_header(line) else {
            continue;
        };
        if start.is_some() && end.is_none() {
            end = Some(i);
        }
        if h == target && start.is_none() {
            start = Some(i);
        }
    }

    let Some(start_idx) = start else {
        let Some(val) = value else {
            return lines.concat();
        };
        if let Some(last) = lines.last() {
            if !last.trim().is_empty() {
                lines.push("\n".to_string());
            }
        }
        lines.push(format!("{}\n", header(path)));
        lines.push(format!("{key}={val}\n"));
        return lines.concat();
    };

    let end_idx = end.unwrap_or(lines.len());
    let mut found: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().take(end_idx).skip(start_idx + 1) {
        if let Some((k, _)) = line.split_once('=') {
            if k.trim() == key {
                found = Some(i);
            }
        }
    }

    if let Some(idx) = found {
        match value {
            None => {
                lines.remove(idx);
            }
            Some(val) => {
                lines[idx] = format!("{key}={val}\n");
            }
        }
        return lines.concat();
    }

    let Some(val) = value else {
        return lines.concat();
    };

    let mut ins = end_idx;
    while ins > start_idx + 1 && lines[ins - 1].trim().is_empty() {
        ins -= 1;
    }
    lines.insert(ins, format!("{key}={val}\n"));
    lines.concat()
}

fn split_keepends(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, ch) in text.char_indices() {
        if ch == '\n' {
            out.push(text[start..=i].to_string());
            start = i + 1;
        }
    }
    if start < text.len() {
        out.push(text[start..].to_string());
    }
    out
}

pub fn with_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

pub fn is_hidden(text: &str) -> bool {
    let g = groups(text);
    let de: Vec<String> = DE.iter().map(|s| (*s).to_string()).collect();
    let Some(map) = g.get(&de) else {
        return false;
    };
    let hidden = map
        .get("Hidden")
        .map(|s| s.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let gnome_off = map
        .get("X-GNOME-Autostart-enabled")
        .map(|s| s.trim().eq_ignore_ascii_case("false"))
        .unwrap_or(false);
    hidden || gnome_off
}

/// POSIX shell-like split (matching `shlex.split` for desktop `Exec=` lines).
pub fn shlex_split(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                let mut closed = false;
                for sc in chars.by_ref() {
                    if sc == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(sc);
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(dc) = chars.next() {
                    if dc == '"' {
                        closed = true;
                        break;
                    }
                    if dc == '\\' {
                        if let Some(&nxt) = chars.peek() {
                            if matches!(nxt, '"' | '\\' | '$' | '`' | '\n') {
                                cur.push(chars.next().unwrap());
                                continue;
                            }
                        }
                    }
                    cur.push(dc);
                }
                if !closed {
                    return None;
                }
            }
            '\\' => {
                in_token = true;
                if let Some(nc) = chars.next() {
                    cur.push(nc);
                } else {
                    return None;
                }
            }
            _ => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    Some(out)
}

/// `argv` of a desktop entry's `Exec=` line with 2-char `%x` field codes removed.
pub fn parse_exec(text: &str) -> Vec<String> {
    let Some(ex) = get(text, DE, "Exec") else {
        return Vec::new();
    };
    let ex = ex.trim();
    if ex.is_empty() {
        return Vec::new();
    }
    let argv = shlex_split(ex)
        .unwrap_or_else(|| ex.split_whitespace().map(|s| s.to_string()).collect());
    argv.into_iter()
        .filter(|a| !(a.len() == 2 && a.starts_with('%')))
        .collect()
}

/// Programs a system autostart entry starts (`[TryExec]`, `[argv[0]]`, or absolute paths in `sh -c`).
pub fn entry_programs(text: &str) -> Vec<String> {
    if let Some(prog) = get(text, DE, "TryExec") {
        let p = prog.trim();
        if !p.is_empty() {
            return vec![p.to_string()];
        }
    }
    let argv = parse_exec(text);
    if argv.is_empty() {
        return Vec::new();
    }
    let base = std::path::Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&argv[0]);
    if !SHELLS.contains(&base) {
        return vec![argv[0].clone()];
    }
    if matches!(base, "sh" | "bash") && argv.len() > 2 && argv[1] == "-c" {
        return extract_shell_exec_paths(&argv[2]);
    }
    Vec::new()
}

fn extract_shell_exec_paths(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = cmd.as_bytes();
    let mut i = 0usize;
    let is_sep = |b: u8| matches!(b, b';' | b'&' | b'|' | b'(');
    let is_path_end = |b: u8| b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b'|' | b')' | b'\'' | b'"');

    while i < bytes.len() {
        let at_start = i == 0;
        let after_sep = i > 0 && is_sep(bytes[i - 1]);
        let after_exec = i >= 5
            && cmd[..i].ends_with("exec")
            && (i == 4 || !bytes[i - 5].is_ascii_alphanumeric());

        if at_start || after_sep {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'/' {
                let start = j;
                while j < bytes.len() && !is_path_end(bytes[j]) {
                    j += 1;
                }
                if j > start + 1 {
                    out.push(cmd[start..j].to_string());
                }
                i = j;
                continue;
            }
        } else if after_exec && bytes[i].is_ascii_whitespace() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'/' {
                let start = j;
                while j < bytes.len() && !is_path_end(bytes[j]) {
                    j += 1;
                }
                if j > start + 1 {
                    out.push(cmd[start..j].to_string());
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Does an autostart entry apply to `desktops`?
/// Returns `(true, None)` when it applies, else `(false, Some(label))`.
pub fn show_in(text: &str, desktops: &[String]) -> (bool, Option<String>) {
    let g = groups(text);
    let de: Vec<String> = DE.iter().map(|s| (*s).to_string()).collect();
    let Some(map) = g.get(&de) else {
        return (true, None);
    };
    let only: Vec<String> = map
        .get("OnlyShowIn")
        .map(|s| {
            s.split(';')
                .map(|x| x.trim().to_ascii_uppercase())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let nots: Vec<String> = map
        .get("NotShowIn")
        .map(|s| {
            s.split(';')
                .map(|x| x.trim().to_ascii_uppercase())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if !only.is_empty() && !only.iter().any(|o| desktops.iter().any(|d| d == o)) {
        let non_vendor: Vec<&String> = only.iter().filter(|x| !x.starts_with("X-")).collect();
        let chosen: Vec<&String> = if non_vendor.is_empty() {
            only.iter().collect()
        } else {
            non_vendor
        };
        let label = chosen
            .into_iter()
            .map(|x| if x == "XFCE" { "Xfce" } else { x.as_str() })
            .collect::<Vec<_>>()
            .join("/");
        return (false, Some(label));
    }

    let mut hit_nots: Vec<String> = nots
        .iter()
        .filter(|n| desktops.iter().any(|d| d == *n))
        .cloned()
        .collect();
    if !hit_nots.is_empty() {
        hit_nots.sort();
        hit_nots.dedup();
        return (false, Some(format!("not {}", hit_nots.join("/"))));
    }

    (true, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_desktop_files_never_panic() {
        let cases = [
            "",
            "\n\n",
            "[",
            "[]",
            "[Desktop Entry",
            "Exec=no group\n",
            "[Desktop Entry]\nExec=\n",
            "[Desktop Entry]\nExec=\"unterminated\n",
            "[Desktop Entry]\nExec='single\n",
            "[Desktop Entry]\nExec=sh -c\n",
            "[Desktop Entry]\nExec=sh -c \"\"\n",
            "[Desktop Entry]\nExec=foo \\\n",
            "[Desktop Entry]\nHidden\nOnlyShowIn=;;;\nNotShowIn=\n",
            "[Desktop Entry]\r\nHidden=true\r\nExec=мої-нотатки --шлях\r\n",
            "[Desktop Entry]\u{0}\nExec=\u{0}\n",
        ];
        let desks = vec!["XFCE".to_string()];
        for c in cases {
            let _ = groups(c);
            let _ = parse_exec(c);
            let _ = entry_programs(c);
            let _ = show_in(c, &desks);
            let _ = is_hidden(c);
            let off = set_key(c, DE, "Hidden", Some("true"));
            assert!(is_hidden(&off), "{c:?}");
            let back = set_key(&off, DE, "Hidden", None);
            assert!(!is_hidden(&back), "{c:?}");
        }
        let long = format!("[Desktop Entry]\nExec={}\n", "a\"b ".repeat(20_000));
        let _ = parse_exec(&long);
        assert_eq!(shlex_split("\"open"), None);
        assert_eq!(shlex_split("'open"), None);
        assert_eq!(shlex_split(""), Some(vec![]));
    }

    #[test]
    fn roundtrip_hidden_byte_identical() {
        let orig = "[Desktop Entry]\nType=Application\nName=Test App\nExec=/usr/bin/foo --bar\n";
        let off = set_key(orig, DE, "Hidden", Some("true"));
        assert!(is_hidden(&off));
        assert!(off.contains("Hidden=true\n"));
        let back = set_key(&off, DE, "Hidden", None);
        assert!(!is_hidden(&back));
        assert_eq!(back, orig);
    }

    #[test]
    fn parse_exec_and_entry_programs() {
        let txt = "[Desktop Entry]\nExec=sh -c \"systemctl --user start x || exec /usr/lib/x/foo\"\n";
        let progs = entry_programs(txt);
        assert_eq!(progs, vec!["/usr/lib/x/foo"]);

        let txt2 = "[Desktop Entry]\nExec=/usr/bin/app \"hello world\" %U\n";
        assert_eq!(parse_exec(txt2), vec!["/usr/bin/app", "hello world"]);
    }

    #[test]
    fn show_in_desktop_matching() {
        let txt = "[Desktop Entry]\nOnlyShowIn=GNOME;\n";
        assert_eq!(show_in(txt, &["XFCE".into()]), (false, Some("GNOME".into())));
        assert_eq!(show_in(txt, &["GNOME".into()]), (true, None));
    }
}
