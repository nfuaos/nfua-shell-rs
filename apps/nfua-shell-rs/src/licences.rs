//! Licence classification, DEP-5 `debian/copyright` generation (`--copyright`),
//! and release-gate licence checks (`licences.py` 1:1).

use crate::env_paths::{fnmatch, run_cmd, AppSpec, ShellContext};
use crate::regex_lite::Regex;
use crate::status::pretty_json_1;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const ART: &str = "CC0-1.0";
pub const CODE: &str = "Unlicense";
pub const DEP5: &str = "https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/";

const PICTURES: &[&str] = &[
    ".png", ".svg", ".svgz", ".jpg", ".jpeg", ".ico", ".xpm", ".gif", ".webp", ".bmp", ".icns",
];
const FONTS: &[&str] = &[
    ".ttf", ".otf", ".woff", ".woff2", ".pcf", ".pcf.gz", ".bdf", ".ttc", ".pfb",
];
const VENDOR_DIRS: &[&str] = &[
    "vendor",
    "vendored",
    "third_party",
    "third-party",
    "3rdparty",
    "_vendor",
    "external",
];
const ART_DIRS: &[&str] = &["assets", "icons", "logo", "artwork", "branding", "avatars"];
const NOT_SHIPPED_DIRS: &[&str] = &[
    "tests",
    "test",
    "shots",
    "design",
    "scratch",
    "packaging",
    "packaging-dev",
    "docs",
    "doc",
    ".git",
    ".github",
    "__pycache__",
    "node_modules",
    ".pytest_cache",
];
const NOT_SHIPPED_SUFFIXES: &[&str] = &[".md", ".pyc", ".pyo", ".orig", ".rej", "~"];
const NOT_SHIPPED_ROOT: &[&str] = &[".gitignore", ".gitattributes", "LICENSE"];

const UNLICENSE_TEXT: &str = r#"This is free and unencumbered software released into the public domain.

Anyone is free to copy, modify, publish, use, compile, sell, or distribute this software, either in
source code form or as a compiled binary, for any purpose, commercial or non-commercial, and by any
means.

In jurisdictions that recognize copyright laws, the author or authors of this software dedicate any
and all copyright interest in the software to the public domain. We make this dedication for the
benefit of the public at large and to the detriment of our heirs and successors. We intend this
dedication to be an overt act of relinquishment in perpetuity of all present and future rights to
this software under copyright law.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

For more information, please refer to <https://unlicense.org/>"#;

const CC0_TEXT: &str = r#"To the extent possible under law, the person who associated CC0 with this work has waived all
copyright and related or neighboring rights to this work, worldwide.

On Debian systems, the complete text of the CC0 1.0 Universal license can be found in
`/usr/share/common-licenses/CC0-1.0'. Online: <https://creativecommons.org/publicdomain/zero/1.0/legalcode>"#;

const GPL2_LATER_TEXT: &str = r#"This program is free software; you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation; either version 2 of the License, or
(at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
GNU General Public License for more details.

On Debian systems, the complete text of the GNU General Public License
Version 2 can be found in `/usr/share/common-licenses/GPL-2'."#;

#[derive(Debug, Clone, Serialize)]
pub struct RootLicenceFile {
    pub present: bool,
    pub file: Option<String>,
    pub spdx: Option<String>,
    pub unlicense: bool,
}

#[derive(Debug, Clone)]
pub struct ThirdPartyEntry {
    pub spdx: Option<String>,
    pub copyright: Option<String>,
    pub files: Vec<String>,
    pub text: String,
    pub source: String,
    pub members: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Classification {
    pub third: BTreeMap<String, ThirdPartyEntry>,
    pub art: Vec<String>,
    pub code: Vec<String>,
    pub unknown: Vec<(String, String)>,
    pub sources: Vec<String>,
    pub root_licence: Option<String>,
    pub fluent_used: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DerivedClasses {
    pub art: Vec<String>,
    pub third: BTreeMap<String, Vec<String>>,
    pub code: Vec<String>,
    pub unknown: Vec<(String, String)>,
}

pub fn default_copyright(ctx: &ShellContext) -> String {
    if let Ok(v) = std::env::var("NFUA_COPYRIGHT") {
        if !v.is_empty() {
            return v;
        }
    }
    if let Ok(text) = fs::read_to_string(ctx.here.join("licences.py")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("COPYRIGHT") {
                if let Some((_, rhs)) = rest.split_once('=') {
                    let trimmed = rhs.trim().trim_matches('"').trim_matches('\'');
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    "2026 NFUA OS Contributors".to_string()
}

pub fn is_licence_filename(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    for pre in &["LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "OFL"] {
        if up == *pre {
            return true;
        }
        if let Some(rest) = up.strip_prefix(pre) {
            if rest.starts_with('.') || rest.starts_with('_') || rest.starts_with('-') {
                return true;
            }
        }
    }
    false
}

pub fn worktree_top(path: &Path) -> bool {
    let mut env = BTreeMap::new();
    for (k, v) in std::env::vars() {
        env.insert(k, v);
    }
    env.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());
    let (rc, out, _) = run_cmd(
        &[
            "git".into(),
            "-C".into(),
            path.to_string_lossy().into_owned(),
            "rev-parse".into(),
            "--show-toplevel".into(),
        ],
        30.0,
        Some(&env),
        None,
    );
    if rc != Some(0) {
        return false;
    }
    let top = fs::canonicalize(out.trim()).unwrap_or_else(|_| PathBuf::from(out.trim()));
    let me = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    top == me
}

pub fn tracked_files(repo: &Path) -> Result<Vec<String>, String> {
    let mut env = BTreeMap::new();
    for (k, v) in std::env::vars() {
        env.insert(k, v);
    }
    env.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());
    let (rc, out, _) = run_cmd(
        &[
            "git".into(),
            "-C".into(),
            repo.to_string_lossy().into_owned(),
            "ls-files".into(),
            "-z".into(),
        ],
        60.0,
        Some(&env),
        None,
    );
    if rc != Some(0) {
        return Err(format!("--copyright: {} is not a git repo", repo.display()));
    }
    let mut files: Vec<String> = out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    files.sort();
    Ok(files)
}

pub fn repo_files(repo: &Path) -> Vec<String> {
    if worktree_top(repo) {
        if let Ok(files) = tracked_files(repo) {
            return files;
        }
    }
    let mut out = Vec::new();
    walk_repo(repo, repo, &mut out);
    out.sort();
    out
}

fn walk_repo(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        let name_s = name.to_string_lossy();
        let p = e.path();
        let Ok(meta) = p.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().into_owned());
            }
        } else if meta.is_dir() {
            if name_s == ".git" || name_s == "__pycache__" {
                continue;
            }
            walk_repo(root, &p, out);
        } else if !name_s.ends_with(".pyc") && !name_s.ends_with(".pyo") {
            if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
}

pub fn detect_spdx(text: &str) -> Option<String> {
    let checks: &[(&str, &str, bool)] = &[
        ("Unlicense", "This is free and unencumbered software released into the public domain", true),
        ("CC0-1.0", r"\bCC0\b|Creative Commons (Legal Code\s+)?CC0|CC0 1\.0 Universal", true),
        ("OFL-1.1", "SIL OPEN FONT LICENSE", true),
        ("Apache-2.0", r"Apache License,?\s+Version 2\.0", true),
        ("LGPL-3.0", r"GNU LESSER GENERAL PUBLIC LICENSE\s+Version 3", true),
        ("LGPL-2.1", r"GNU LESSER GENERAL PUBLIC LICENSE\s+Version 2\.1", true),
        ("GPL-3.0", r"GNU GENERAL PUBLIC LICENSE\s+Version 3", true),
        ("GPL-2.0", r"GNU GENERAL PUBLIC LICENSE\s+Version 2", true),
        ("MPL-2.0", r"Mozilla Public License,?\s+(Version|v\.?)\s*2\.0", true),
        ("BSD-3-Clause", r"Redistribution and use in source and binary forms(?s:.*)Neither the name", false),
        ("BSD-2-Clause", "Redistribution and use in source and binary forms", true),
        ("MIT", "Permission is hereby granted, free of charge", true),
        ("ISC", r"Permission to use, copy, modify, and(/or)? distribute this software for any purpose", true),
    ];
    for &(spdx, pat, icase) in checks {
        if let Ok(rx) = Regex::with_flags(pat, icase, false) {
            if rx.is_match(text) {
                return Some(spdx.to_string());
            }
        }
    }
    for line in text.lines() {
        let trimmed = line.trim_start();
        for pre in &["License:", "Licence:", "SPDX-License-Identifier:"] {
            if trimmed.len() >= pre.len()
                && trimmed[..pre.len()].eq_ignore_ascii_case(pre)
            {
                let rest = trimmed[pre.len()..].trim();
                let token: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
                    .collect();
                if !token.is_empty() {
                    return Some(match token.to_ascii_lowercase().as_str() {
                        "mit" => "MIT".into(),
                        "unlicense" => "Unlicense".into(),
                        "cc0" | "cc0-1.0" => "CC0-1.0".into(),
                        _ => token,
                    });
                }
            }
        }
    }
    None
}

pub fn root_licence_file(repo: &Path, files: Option<&[String]>) -> RootLicenceFile {
    let mut names: Vec<String> = match files {
        Some(fs_list) => fs_list
            .iter()
            .filter(|f| !f.contains('/') && is_licence_filename(f))
            .cloned()
            .collect(),
        None => fs::read_dir(repo)
            .ok()
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| is_licence_filename(n))
                    .collect()
            })
            .unwrap_or_default(),
    };
    names.sort_by(|a, b| {
        let ka = (!a.to_ascii_uppercase().starts_with("LICEN"), a.as_str());
        let kb = (!b.to_ascii_uppercase().starts_with("LICEN"), b.as_str());
        ka.cmp(&kb)
    });
    for n in names {
        if let Ok(bytes) = fs::read(repo.join(&n)) {
            let text = String::from_utf8_lossy(&bytes[..bytes.len().min(200_000)]);
            let spdx = detect_spdx(&text).unwrap_or_else(|| "unknown".into());
            let unl = spdx == CODE;
            return RootLicenceFile {
                present: true,
                file: Some(n),
                spdx: Some(spdx),
                unlicense: unl,
            };
        }
    }
    RootLicenceFile {
        present: false,
        file: None,
        spdx: None,
        unlicense: false,
    }
}

pub fn shipped(files: &[String], extra: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for rel in files {
        let parts: Vec<&str> = rel.split('/').collect();
        if parts[..parts.len() - 1]
            .iter()
            .any(|p| NOT_SHIPPED_DIRS.contains(p) || p.ends_with("-dev"))
        {
            continue;
        }
        if NOT_SHIPPED_SUFFIXES.iter().any(|s| rel.ends_with(s))
            || (parts.len() == 1 && NOT_SHIPPED_ROOT.contains(&rel.as_str()))
        {
            continue;
        }
        let listed = extra.iter().any(|pat| {
            if pat.ends_with('/') {
                rel.starts_with(pat.as_str())
            } else {
                rel == pat || fnmatch(rel, pat)
            }
        });
        if listed {
            continue;
        }
        out.push(rel.clone());
    }
    out
}

pub fn notice_of(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let rest = if trimmed.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("copyright") {
            Some(trimmed[9..].trim())
        } else if trimmed.len() >= 3 && trimmed[..3].eq_ignore_ascii_case("(c)") {
            Some(trimmed[3..].trim())
        } else {
            trimmed.strip_prefix('©').map(str::trim)
        };
        if let Some(mut holder) = rest {
            if holder.len() >= 3 && holder[..3].eq_ignore_ascii_case("(c)") {
                holder = holder[3..].trim();
            } else if let Some(h) = holder.strip_prefix('©') {
                holder = h.trim();
            }
            let low = holder.to_ascii_lowercase();
            if holder.is_empty()
                || low.starts_with("and related")
                || low.starts_with("law")
                || low.starts_with("notice")
                || low.starts_with("holders")
            {
                continue;
            }
            return Some(holder.to_string());
        }
    }
    None
}

pub fn source_holders(text: &str) -> Option<String> {
    let mut holder = notice_of(text)?;
    if holder.len() >= 10 && holder[..9].eq_ignore_ascii_case("copyright") {
        holder = holder[9..].trim().to_string();
    }
    if let Some((before, _)) = holder.split_once(": ") {
        holder = before.trim().to_string();
    }
    let clean = holder.trim_end_matches([';', ',']).trim().to_string();
    if clean.is_empty() { None } else { Some(clean) }
}

fn licence_folders(repo: &Path, files: &[String]) -> BTreeMap<String, ThirdPartyEntry> {
    let mut out: BTreeMap<String, ThirdPartyEntry> = BTreeMap::new();
    let mut from_source: BTreeSet<String> = BTreeSet::new();
    for f in files {
        let Some((d, n)) = f.rsplit_once('/') else {
            continue;
        };
        let top = d.split('/').next().unwrap_or("");
        if top == "packaging" || top == "packaging-dev" {
            continue;
        }
        if !is_licence_filename(n) && n != "SOURCE.txt" {
            continue;
        }
        let text = fs::read(repo.join(f))
            .map(|b| String::from_utf8_lossy(&b[..b.len().min(200_000)]).into_owned())
            .unwrap_or_default();
        if n == "SOURCE.txt" {
            let has_lic = text.lines().any(|l| {
                let t = l.trim_start();
                (t.len() >= 8 && t[..8].eq_ignore_ascii_case("license:"))
                    || (t.len() >= 8 && t[..8].eq_ignore_ascii_case("licence:"))
            });
            if !has_lic {
                continue;
            }
        }
        let e = out.entry(d.to_string()).or_insert_with(|| ThirdPartyEntry {
            spdx: None,
            copyright: None,
            files: Vec::new(),
            text: String::new(),
            source: String::new(),
            members: Vec::new(),
        });
        e.files.push(f.clone());
        if n == "SOURCE.txt" {
            e.source = text.clone();
            if e.spdx.is_none() {
                let lic_lines: Vec<&str> = text
                    .lines()
                    .filter(|l| {
                        let t = l.trim_start();
                        (t.len() >= 8 && t[..8].eq_ignore_ascii_case("license:"))
                            || (t.len() >= 8 && t[..8].eq_ignore_ascii_case("licence:"))
                    })
                    .collect();
                e.spdx = detect_spdx(&lic_lines.join("\n"));
            }
            if let Some(sh) = source_holders(&text) {
                e.copyright = Some(sh);
                from_source.insert(d.to_string());
            }
        } else {
            if let Some(sp) = detect_spdx(&text) {
                e.spdx = Some(sp);
            }
            if !from_source.contains(d) && e.copyright.is_none() {
                e.copyright = notice_of(&text);
            }
            if e.text.is_empty() {
                e.text = text;
            }
        }
    }
    out
}

fn manifest_info(repo: &Path) -> (BTreeSet<String>, Vec<String>, bool) {
    let man = repo.join("assets/slots.json");
    let Ok(text) = fs::read_to_string(&man) else {
        return (BTreeSet::new(), Vec::new(), false);
    };
    let Ok(data) = serde_json::from_str::<JsonValue>(&text) else {
        return (BTreeSet::new(), Vec::new(), false);
    };
    let root_rel = data.get("root").and_then(JsonValue::as_str).unwrap_or(".");
    let root = normalize_path(&man.parent().unwrap().join(root_rel));
    let repo_norm = normalize_path(repo);
    let mut cur = BTreeSet::new();
    let mut sources = Vec::new();
    let mut fluent = false;
    if let Some(slots) = data.get("slots").and_then(JsonValue::as_array) {
        for s in slots {
            let c = s.get("current").and_then(JsonValue::as_str).unwrap_or("");
            let fb = s.get("fallback").and_then(JsonValue::as_str).unwrap_or("");
            if c.starts_with("fluent:") || fb.starts_with("fluent:") {
                fluent = true;
            }
            if !c.is_empty()
                && !c.starts_with("glyph:")
                && !c.starts_with("theme:")
                && !c.starts_with("fluent:")
            {
                let full = normalize_path(&root.join(c));
                if let Ok(rel) = full.strip_prefix(&repo_norm) {
                    cur.insert(rel.to_string_lossy().into_owned());
                }
            }
            if let Some(src) = s.get("source").and_then(JsonValue::as_str) {
                if !src.is_empty() {
                    sources.push(src.to_string());
                }
            }
        }
    }
    (cur, sources, fluent)
}

fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

fn is_prebuilt_binary(p: &Path) -> bool {
    if p.symlink_metadata()
        .map(|m| m.file_type().is_symlink() || !m.is_file())
        .unwrap_or(true)
    {
        return false;
    }
    let Ok(mut f) = fs::File::open(p) else {
        return false;
    };
    let mut head = [0u8; 4];
    use std::io::Read;
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    (n >= 4 && &head == b"\x7fELF") || (n >= 2 && &head[..2] == b"MZ")
}

pub fn classify(repo: &Path, files: Option<&[String]>) -> Classification {
    let owned;
    let files = match files {
        Some(f) => f,
        None => {
            owned = repo_files(repo);
            &owned
        }
    };
    let lic = licence_folders(repo, files);
    let (cur, sources, fluent_used) = manifest_info(repo);

    let mut root_names: Vec<&String> = files
        .iter()
        .filter(|f| !f.contains('/') && is_licence_filename(f))
        .collect();
    root_names.sort_by(|a, b| {
        let ka = (!a.to_ascii_uppercase().starts_with("LICEN"), a.as_str());
        let kb = (!b.to_ascii_uppercase().starts_with("LICEN"), b.as_str());
        ka.cmp(&kb)
    });
    let root_licence = root_names.first().map(|n| {
        fs::read(repo.join(n))
            .ok()
            .and_then(|b| detect_spdx(&String::from_utf8_lossy(&b[..b.len().min(200_000)])))
            .unwrap_or_else(|| "unknown".into())
    });

    let mut third: BTreeMap<String, ThirdPartyEntry> = BTreeMap::new();
    let mut art = Vec::new();
    let mut code = Vec::new();
    let mut unknown = Vec::new();

    for f in files {
        let parts: Vec<&str> = f.split('/').collect();
        let owner = (1..parts.len())
            .rev()
            .map(|i| parts[..i].join("/"))
            .find(|cand| lic.contains_key(cand));
        let low = f.to_ascii_lowercase();
        if let Some(own) = owner {
            let entry = third.entry(own.clone()).or_insert_with(|| lic[&own].clone());
            entry.members.push(f.clone());
            if entry.spdx.is_none() {
                unknown.push((
                    f.clone(),
                    format!(
                        "its folder {}/ has a licence file with no licence this tool knows",
                        own
                    ),
                ));
            }
            continue;
        }
        if parts[..parts.len() - 1]
            .iter()
            .any(|p| VENDOR_DIRS.contains(&p.to_ascii_lowercase().as_str()))
        {
            unknown.push((f.clone(), "vendored code without a licence file next to it".into()));
            continue;
        }
        if FONTS.iter().any(|ext| low.ends_with(ext)) {
            unknown.push((f.clone(), "a font file without a licence file next to it".into()));
            continue;
        }
        if PICTURES.iter().any(|ext| low.ends_with(ext)) {
            if cur.contains(f)
                || ART_DIRS.contains(&parts[0])
                || parts[..parts.len() - 1].iter().any(|p| ART_DIRS.contains(p))
            {
                art.push(f.clone());
            } else {
                unknown.push((
                    f.clone(),
                    "a picture that is not NFUA art (not under assets/ or named by slots.json)"
                        .into(),
                ));
            }
            continue;
        }
        if is_prebuilt_binary(&repo.join(f)) {
            unknown.push((
                f.clone(),
                "a prebuilt binary without a licence file next to it".into(),
            ));
            continue;
        }
        code.push(f.clone());
    }

    Classification {
        third,
        art,
        code,
        unknown,
        sources,
        root_licence,
        fluent_used,
    }
}

pub fn root_matches(found: Option<&str>, expected: &str) -> bool {
    let Some(f) = found else { return false };
    if expected == "GPL-2.0-or-later" {
        f == "GPL-2.0" || f == "GPL-2.0-or-later"
    } else {
        f == expected
    }
}

pub fn release_problems(res: &Classification, expected_root: &str) -> Vec<String> {
    let mut out: Vec<String> = res
        .unknown
        .iter()
        .map(|(f, why)| format!("{}: no known licence ({})", f, why))
        .collect();
    if res.root_licence.is_none() {
        if expected_root == CODE {
            out.push("no LICENSE file at the repo root (every code repo ships the Unlicense text as LICENSE)".into());
        } else {
            out.push(format!(
                "no LICENSE/COPYING file at the repo root (expected {})",
                expected_root
            ));
        }
    } else if !root_matches(res.root_licence.as_deref(), expected_root) {
        out.push(format!(
            "the root LICENSE is {}, not {}",
            res.root_licence.as_deref().unwrap_or("unknown"),
            if expected_root == CODE {
                "the Unlicense"
            } else {
                expected_root
            }
        ));
    }
    out
}

pub fn derived_classes(
    res: &Classification,
    derived: &BTreeMap<String, Vec<String>>,
) -> DerivedClasses {
    let mut out = DerivedClasses::default();
    let art_set: BTreeSet<&str> = res.art.iter().map(String::as_str).collect();
    let code_set: BTreeSet<&str> = res.code.iter().map(String::as_str).collect();
    let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, e) in &res.third {
        for m in &e.members {
            owner.insert(m.as_str(), k.as_str());
        }
    }
    let mut every: BTreeSet<&str> = BTreeSet::new();
    every.extend(art_set.iter().copied());
    every.extend(code_set.iter().copied());
    every.extend(owner.keys().copied());
    for (f, _) in &res.unknown {
        every.insert(f.as_str());
    }

    for (dst, srcs) in derived {
        let found: Vec<&str> = every
            .iter()
            .copied()
            .filter(|f| srcs.iter().any(|g| fnmatch(f, g)))
            .collect();
        if found.is_empty() {
            out.unknown.push((
                dst.clone(),
                format!("derived from {}: no such file in the repo", srcs.join(", ")),
            ));
            continue;
        }
        let mut kinds: BTreeSet<String> = BTreeSet::new();
        for f in &found {
            if art_set.contains(f) {
                kinds.insert("art".into());
            } else if let Some(own) = owner.get(f) {
                kinds.insert(format!("third:{}", own));
            } else if code_set.contains(f) {
                kinds.insert("code".into());
            } else {
                kinds.insert("unknown".into());
            }
        }
        if kinds.len() != 1 || kinds.contains("unknown") {
            out.unknown.push((
                dst.clone(),
                format!(
                    "derived from {}: sources of {}",
                    srcs.join(", "),
                    if kinds.contains("unknown") {
                        "an unknown licence"
                    } else {
                        "different licences"
                    }
                ),
            ));
            continue;
        }
        let k = kinds.into_iter().next().unwrap();
        if k == "art" {
            out.art.push(dst.clone());
        } else if k == "code" {
            out.code.push(dst.clone());
        } else if let Some(folder) = k.strip_prefix("third:") {
            out.third
                .entry(folder.to_string())
                .or_default()
                .push(dst.clone());
        }
    }
    out
}

fn wrap_dep5(text: &str) -> String {
    text.trim_matches('\n')
        .lines()
        .map(|l| {
            if l.trim().is_empty() {
                " .".to_string()
            } else {
                format!(" {}", l)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[allow(clippy::too_many_arguments)]
pub fn dep5(
    app_name: &str,
    res: &Classification,
    roots: &[PathBuf],
    derived: &BTreeMap<String, Vec<String>>,
    root_licence: Option<&str>,
    root_copyright: Option<&str>,
    default_holder: &str,
    fluent_dir: Option<&Path>,
) -> String {
    let dv = derived_classes(res, derived);
    let main_licence = root_licence.unwrap_or(CODE);
    let holders: Vec<&str> = root_copyright
        .unwrap_or("")
        .split([';', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let main_copyright = if holders.is_empty() {
        default_holder.to_string()
    } else {
        holders.join("\n           ")
    };

    let mut out = vec![
        format!("Format: {}", DEP5),
        format!("Upstream-Name: {}", app_name),
        String::new(),
        "Files: *".to_string(),
        format!("Copyright: {}", main_copyright),
        format!("License: {}", main_licence),
    ];
    if main_licence == CODE {
        out.push("Comment: NFUA code (all of it is released under the Unlicense).".to_string());
    }
    out.push(String::new());

    let mut used: BTreeSet<String> = BTreeSet::new();
    used.insert(main_licence.to_string());

    if !res.art.is_empty() {
        let mut prov: BTreeMap<String, bool> = BTreeMap::new();
        for s in &res.sources {
            if s.starts_with('/') {
                continue;
            }
            let name = s.split('/').next().unwrap_or("");
            if !name.is_empty() && !prov.contains_key(name) {
                let found = roots.iter().any(|r| r.join(name).join("PROVENANCE.md").is_file());
                prov.insert(name.to_string(), found);
            }
        }
        let mut comment =
            "NFUA art: icons from the user's own sets, the NFUA logo and artwork.".to_string();
        if !dv.art.is_empty() {
            comment.push_str(&format!(
                "\n The package makes {} from this art when it is built (the same licence).",
                dv.art.join(", ")
            ));
        }
        if !prov.is_empty() {
            let p_str = prov
                .iter()
                .map(|(k, &v)| {
                    format!(
                        "{}: {}",
                        k,
                        if v {
                            "PROVENANCE.md of the set"
                        } else {
                            "PROVENANCE.md not found"
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            comment.push_str(&format!("\n Provenance: {}", p_str));
        }
        let mut art_files = res.art.clone();
        art_files.sort();
        art_files.extend(dv.art.iter().cloned());
        out.push(format!("Files: {}", art_files.join("\n       ")));
        out.push(format!("Copyright: {}", default_holder));
        out.push(format!("License: {}", ART));
        out.push(format!("Comment: {}", comment));
        out.push(String::new());
        used.insert(ART.to_string());
    }

    let mut third_texts: BTreeMap<String, String> = BTreeMap::new();
    for (folder, e) in &res.third {
        let Some(spdx) = &e.spdx else { continue };
        let mut flist = vec![format!("{}/*", folder)];
        if let Some(dv_t) = dv.third.get(folder) {
            flist.extend(dv_t.iter().cloned());
        }
        let holders: Vec<&str> = e
            .copyright
            .as_deref()
            .unwrap_or("")
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let copy_str = if holders.is_empty() {
            format!("the upstream authors (see {})", e.files.join(", "))
        } else {
            holders.join("\n           ")
        };
        out.push(format!("Files: {}", flist.join("\n       ")));
        out.push(format!("Copyright: {}", copy_str));
        out.push(format!("License: {}", spdx));
        if let Some(src_line) = e.source.lines().map(str::trim).find(|l| {
            !l.is_empty()
                && !l.to_ascii_lowercase().starts_with("copyright")
                && !l.to_ascii_lowercase().starts_with("(c)")
                && !l.starts_with('©')
                && !l.to_ascii_lowercase().starts_with("license:")
                && !l.to_ascii_lowercase().starts_with("licence:")
        }) {
            out.push(format!(
                "Comment: {}",
                src_line.chars().take(200).collect::<String>()
            ));
        }
        out.push(String::new());
        used.insert(spdx.clone());
        if !e.text.is_empty() && !third_texts.contains_key(spdx) {
            third_texts.insert(spdx.clone(), e.text.clone());
        }
    }

    if res.fluent_used && !res.third.contains_key("nfua_common/data/fluent") {
        let fdir = fluent_dir.filter(|d| d.join("LICENSE").is_file());
        let lic_text = fdir
            .and_then(|d| fs::read_to_string(d.join("LICENSE")).ok())
            .unwrap_or_default();
        let src_note = fdir
            .and_then(|d| fs::read_to_string(d.join("SOURCE.txt")).ok())
            .and_then(|s| s.lines().map(str::trim).find(|l| !l.is_empty()).map(String::from))
            .unwrap_or_default();
        let holder = if !lic_text.is_empty() {
            notice_of(&lic_text)
        } else {
            None
        };
        let comment = format!(
            "Bundled runtime fallback icons from python3-nfua-common (referenced by assets/slots.json){}",
            if src_note.is_empty() {
                ".".to_string()
            } else {
                format!(": {}", src_note.chars().take(200).collect::<String>())
            }
        );
        out.push("Files: usr/lib/python3/dist-packages/nfua_common/data/fluent/*".to_string());
        out.push(format!(
            "Copyright: {}",
            holder.unwrap_or_else(|| "the upstream authors (see python3-nfua-common)".into())
        ));
        out.push("License: MIT".to_string());
        out.push(format!("Comment: {}", comment));
        out.push(String::new());
        used.insert("MIT".to_string());
        if !lic_text.is_empty() && !third_texts.contains_key("MIT") {
            third_texts.insert("MIT".to_string(), lic_text);
        }
    }

    for spdx in used {
        out.push(format!("License: {}", spdx));
        let body = match spdx.as_str() {
            CODE => Some(UNLICENSE_TEXT),
            ART => Some(CC0_TEXT),
            "GPL-2.0-or-later" => Some(GPL2_LATER_TEXT),
            _ => third_texts.get(&spdx).map(String::as_str),
        };
        if let Some(b) = body {
            out.push(wrap_dep5(b));
        } else {
            out.push(" On Debian systems the full text is in /usr/share/common-licenses/.".into());
        }
        out.push(String::new());
    }

    format!("{}\n", out.join("\n").trim_end_matches('\n'))
}

pub fn cmd_copyright(
    ctx: &ShellContext,
    names: &[String],
    tree: Option<&str>,
    write_path: Option<&str>,
    as_json: bool,
) -> Result<i32, String> {
    if names.len() != 1 {
        return Err("--copyright takes one app: --copyright settings".into());
    }
    let chosen = ctx.pick(names, "--copyright")?;
    let app: &AppSpec = chosen[0];
    let folder = match tree {
        Some(t) => {
            let map = crate::brand::release_trees(ctx, &[t.to_string()], &[app], false)?;
            map.get(&app.dir)
                .cloned()
                .unwrap_or_else(|| fs::canonicalize(t).unwrap_or_else(|_| PathBuf::from(t)))
        }
        None => app.path.clone(),
    };
    let files = repo_files(&folder);
    let res = classify(&folder, Some(&files));
    let roots = crate::brand::asset_source_roots(ctx);
    let fluent_dir = ctx
        .lib_dir()
        .map(|d| d.join("nfua_common/data/fluent"))
        .filter(|d| d.is_dir())
        .or_else(|| {
            crate::env_paths::installed_library_dir()
                .map(|d| d.join("data/fluent"))
                .filter(|d| d.is_dir())
        });
    let upstream = &app.new_dir;
    let holder = default_copyright(ctx);
    let text = dep5(
        upstream,
        &res,
        &roots,
        &app.derived_licence,
        app.root_licence.as_deref(),
        app.copyright.as_deref(),
        &holder,
        fluent_dir.as_deref(),
    );
    let dv = derived_classes(&res, &app.derived_licence);
    let mut unknown = res.unknown.clone();
    unknown.extend(dv.unknown.iter().cloned());
    for (f, why) in &unknown {
        eprintln!("UNKNOWN licence: {} ({})", f, why);
    }

    let mut dest_str: Option<String> = None;
    if let Some(w) = write_path {
        let dest = PathBuf::from(crate::env_paths::expand_tilde(w, &ctx.home));
        let dest = if dest.is_absolute() {
            dest
        } else {
            std::env::current_dir().unwrap_or_default().join(dest)
        };
        if dest.exists() {
            let head = fs::read_to_string(&dest).unwrap_or_default();
            if !head.starts_with(&format!("Format: {}", DEP5)) {
                return Err(format!(
                    "--write: {} exists and is not a DEP-5 copyright file: left alone",
                    dest.display()
                ));
            }
        }
        if let Some(p) = dest.parent() {
            let _ = fs::create_dir_all(p);
        }
        let tmp = PathBuf::from(format!("{}.tmp", dest.display()));
        fs::write(&tmp, &text).map_err(|e| format!("cannot write {}: {}", dest.display(), e))?;
        fs::rename(&tmp, &dest).map_err(|e| format!("cannot replace {}: {}", dest.display(), e))?;
        dest_str = Some(dest.to_string_lossy().into_owned());
    }

    if as_json {
        let main_lic = app.root_licence.as_deref().unwrap_or(CODE);
        let lf = root_licence_file(&folder, Some(&files));
        let json_obj = serde_json::json!({
            "app": app.id,
            "repo": upstream,
            "path": folder.to_string_lossy(),
            "exported": !worktree_top(&folder),
            "upstream_name": upstream,
            "root_licence": res.root_licence,
            "licence_file": lf,
            "counts": {
                "files": files.len(),
                "code": res.code.len(),
                "art": res.art.len(),
                "third_party_folders": res.third.len(),
                "unknown": unknown.len(),
                "derived": app.derived_licence.len(),
            },
            "unknown": unknown.iter().map(|(f, why)| serde_json::json!({"file": f, "why": why})).collect::<Vec<_>>(),
            "third_party": res.third.iter().map(|(k, v)| serde_json::json!({
                "folder": k, "spdx": v.spdx, "copyright": v.copyright
            })).collect::<Vec<_>>(),
            "derived": app.derived_licence.iter().map(|(dst, src)| {
                let lic: Option<&str> = if dv.art.contains(dst) {
                    Some(ART)
                } else if dv.code.contains(dst) {
                    Some(main_lic)
                } else {
                    dv.third.iter().find(|(_, v)| v.contains(dst)).and_then(|(k, _)| res.third.get(k).and_then(|e| e.spdx.as_deref()))
                };
                serde_json::json!({"path": dst, "from": if src.len() == 1 { serde_json::json!(src[0]) } else { serde_json::json!(src) }, "licence": lic})
            }).collect::<Vec<_>>(),
            "text": text,
            "written": dest_str,
        });
        println!("{}", pretty_json_1(&json_obj));
    } else if let Some(d) = dest_str {
        println!(
            "wrote {}: {} code, {} art, {} third-party folder{}, {} unknown",
            d,
            res.code.len(),
            res.art.len(),
            res.third.len(),
            if res.third.len() == 1 { "" } else { "s" },
            unknown.len()
        );
    } else {
        print!("{}", text);
    }

    Ok(if unknown.is_empty() { 0 } else { 1 })
}
