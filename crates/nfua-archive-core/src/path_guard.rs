//! Which member names may be written below a destination.
//!
//! Names are checked lexically before anything touches the disk; the sink then refuses to
//! follow any symlink on the way, so a name that passes here still cannot leave the root.

/// Deepest member path accepted.
pub const MAX_DEPTH: usize = 64;
/// Longest single path component, in bytes.
pub const MAX_SEGMENT: usize = 255;
/// Longest member path, in bytes.
pub const MAX_PATH: usize = 4096;

/// Validate and normalize an archive member path, blocking every zip-slip / traversal form:
/// NUL, absolute paths, drive prefixes (`C:`), UNC paths (`\\host\share`), any `..` segment,
/// over-long components or paths, and nesting deeper than [`MAX_DEPTH`]. `\` counts as a
/// separator. Empty and `.` segments are dropped. Returns the clean `a/b/c` form.
pub fn safe_archive_member_path(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("Archive member contains NUL byte".into());
    }
    if raw.len() > MAX_PATH {
        return Err("Archive member path is too long".into());
    }
    let norm = raw.replace('\\', "/");
    if norm.starts_with('/') {
        return Err(format!("Blocked absolute archive path: {raw}"));
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("Blocked drive-prefixed archive path: {raw}"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("Blocked directory traversal (..) in archive path: {raw}"));
        }
        if seg.len() > MAX_SEGMENT {
            return Err(format!("Archive path segment too long: {seg}"));
        }
        parts.push(seg);
        if parts.len() > MAX_DEPTH {
            return Err("Archive path nesting exceeds safe depth limit".into());
        }
    }
    if parts.is_empty() {
        return Err("Empty archive member path".into());
    }
    Ok(parts.join("/"))
}

/// The name to write for a checked path: C0 control characters become `_` so a file name can
/// never carry a terminal escape or line break. `true` when something was replaced.
pub fn sanitize_controls(clean: &str) -> (String, bool) {
    let mut changed = false;
    let out = clean
        .chars()
        .map(|c| {
            if (c as u32) < 0x20 || c == '\u{7f}' {
                changed = true;
                '_'
            } else {
                c
            }
        })
        .collect();
    (out, changed)
}

/// Whether a symlink at member path `link` pointing at `target` stays inside the root when
/// resolved lexically from the link's directory. Absolute targets and NULs never do.
pub fn symlink_stays_inside(link: &str, target: &str) -> bool {
    if target.is_empty() || target.contains('\0') || target.starts_with('/') || target.starts_with('\\') {
        return false;
    }
    let tb = target.as_bytes();
    if tb.len() >= 2 && tb[0].is_ascii_alphabetic() && tb[1] == b':' {
        return false;
    }
    let mut depth: Vec<&str> = link.split('/').filter(|s| !s.is_empty()).collect();
    depth.pop();
    for seg in target.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if depth.pop().is_none() {
                    return false;
                }
            }
            s => depth.push(s),
        }
    }
    true
}

/// Strict form of [`symlink_stays_inside`] for links that are actually created: the target,
/// walked component by component from the link's directory, must stay inside the link's own
/// top-level item (publishing may rename top-level items, so a link into another one could
/// end up naming something else) and must never step through a path in `links` (another link
/// of the same job, which the kernel would follow).
pub fn symlink_target_ok(link: &str, target: &str, links: &dyn Fn(&str) -> bool) -> bool {
    if !symlink_stays_inside(link, target) {
        return false;
    }
    let mut cur: Vec<&str> = link.split('/').filter(|s| !s.is_empty()).collect();
    cur.pop();
    let Some(&top) = cur.first() else {
        // A link at the top level could only point at another top-level item.
        return false;
    };
    for seg in target.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => {
                cur.pop();
            }
            s => cur.push(s),
        }
        if cur.first() != Some(&top) || links(&cur.join("/")) {
            return false;
        }
    }
    cur.len() > 1
}

/// `("a/b", "c")` for `"a/b/c"`.
pub fn split_member(member: &str) -> (&str, &str) {
    member.rsplit_once('/').unwrap_or(("", member))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_links_stay_in_their_item_and_never_chain() {
        let none = |_: &str| false;
        assert!(symlink_target_ok("top/a/l", "../b/f", &none));
        assert!(!symlink_target_ok("top/l", "../other/f", &none), "another top-level item");
        assert!(!symlink_target_ok("l", "top/f", &none), "a top-level link");
        assert!(!symlink_target_ok("top/l", "..", &none));
        // `top/up -> ..` makes `top/up/../..` escape although it looks inside.
        let links = |p: &str| p == "top/d/up";
        assert!(!symlink_target_ok("top/x", "d/up/../f", &links));
        assert!(symlink_target_ok("top/x", "d/f", &links));
    }

    #[test]
    fn zip_slip_forms_are_refused() {
        let long_seg = "a".repeat(256);
        let deep = vec!["d"; 65].join("/");
        let long_path = format!("{}/x", vec!["abcdefgh"; 460].join("/"));
        for bad in [
            "../e",
            "a/../../e",
            "a/..",
            "/etc/x",
            "C:\\x",
            "c:/x",
            "..\\..\\x",
            "\\\\host\\s\\x",
            "a\0b",
            long_seg.as_str(),
            deep.as_str(),
            long_path.as_str(),
            "",
            "./.",
            "//",
        ] {
            assert!(safe_archive_member_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn harmless_names_are_normalized() {
        assert_eq!(safe_archive_member_path("./a//b/./c").unwrap(), "a/b/c");
        assert_eq!(safe_archive_member_path("dir\\file.txt").unwrap(), "dir/file.txt");
        assert_eq!(safe_archive_member_path("a/b/").unwrap(), "a/b");
        assert_eq!(safe_archive_member_path("Звіт_2026/їжак ґанок є.txt").unwrap(), "Звіт_2026/їжак ґанок є.txt");
        assert_eq!(safe_archive_member_path("..a/b..").unwrap(), "..a/b..", "dots inside names are fine");
        let ok255 = "ї".repeat(127) + "a";
        assert_eq!(ok255.len(), 255);
        assert!(safe_archive_member_path(&ok255).is_ok());
        assert!(safe_archive_member_path(&vec!["d"; 64].join("/")).is_ok());
    }

    #[test]
    fn controls_become_underscores() {
        assert_eq!(sanitize_controls("a\nb\x1b[31m"), ("a_b_[31m".to_string(), true));
        assert_eq!(sanitize_controls("plain"), ("plain".to_string(), false));
    }

    #[test]
    fn symlink_targets() {
        assert!(symlink_stays_inside("a/b/l", "../c"));
        assert!(symlink_stays_inside("l", "x/y"));
        assert!(symlink_stays_inside("a/l", "../x"));
        assert!(!symlink_stays_inside("l", "../x"));
        assert!(!symlink_stays_inside("a/l", "../../x"));
        assert!(!symlink_stays_inside("l", "/etc"));
        assert!(!symlink_stays_inside("l", "C:/x"));
        assert!(!symlink_stays_inside("l", ""));
        assert!(!symlink_stays_inside("l", "a\0b"));
        assert!(!symlink_stays_inside("a/l", "..\\..\\x"));
    }
}
