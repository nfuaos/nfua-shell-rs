//! App configuration, CLI key schema, external app launcher, and headless CLI commands.

use crate::fontdb::{self, Conflict, Decision};
use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::ipc;
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const APP: &str = "nfua-fontmgr";
pub const SHORT: &str = "fontmgr";

pub fn options_file() -> PathBuf {
    if let Ok(over) = env::var("NFUA_FONTMGR_CONFIG") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::config_dir(SHORT)
        .unwrap_or_else(|_| fontdb::config_home().join("nfua").join(SHORT))
        .join("config.json")
}

pub fn socket_path() -> PathBuf {
    ipc::socket_path(APP, false)
}

pub fn key_table() -> KeyTable {
    let mut kt = KeyTable::new();
    kt.insert(
        "view",
        KeySpec::word(
            "icons",
            &["icons", "details"],
            "the Fonts folder's view: Large icons or Details",
        ),
    );
    kt.insert(
        "refresh",
        KeySpec::Action {
            help: "read the installed fonts again (F5)".into(),
        },
    );
    kt
}

pub fn stopped_state() -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    for (k, v) in theme::status_fields(ThemeTarget::Apps) {
        st.insert(k, v);
    }
    let sm = theme::font_smoothing();
    st.insert("font_smoothing".into(), json!(sm.as_str()));
    for (k, v) in fontdb::summary() {
        st.insert(k, v);
    }
    st
}

pub fn load_view_option() -> String {
    let map = config::read(&options_file());
    match map.get("view").and_then(Value::as_str) {
        Some("details") => "details".to_string(),
        _ => "icons".to_string(),
    }
}

pub fn save_view_option(view: &str) {
    let p = options_file();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut patch = Map::new();
    patch.insert("view".into(), json!(view));
    let _ = config::merge_write(&p, &patch, &[], true);
}

pub fn shell_families() -> Vec<String> {
    let mut out = Vec::new();
    let roles = config::read(&theme::font_roles_file());
    for key in ["ui", "mono", "title", "heading"] {
        if let Some(entry) = roles.get(key) {
            if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(s)) {
                    out.push(s.to_string());
                }
            } else if let Some(s) = entry
                .get("family")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(s)) {
                    out.push(s.to_string());
                }
            }
        }
    }
    if let Some(ui) = theme::ui_font_family() {
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&ui)) {
            out.push(ui);
        }
    }
    if let Ok(res) = Command::new("fc-match")
        .args(["-f", "%{family[0]}", "sans-serif"])
        .output()
    {
        if res.status.success() {
            let fam = String::from_utf8_lossy(&res.stdout).trim().to_string();
            if !fam.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&fam)) {
                out.push(fam);
            }
        }
    }
    out
}

pub fn find_in_path(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn find_charmap() -> Option<String> {
    for name in ["gucharmap", "kcharselect", "gnome-characters"] {
        if let Some(p) = find_in_path(name) {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn launch_external(argv: &[&str]) -> bool {
    if argv.is_empty() {
        return false;
    }
    if let Ok(logp) = env::var("NFUA_FONTMGR_LAUNCH_LOG") {
        if !logp.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&logp) {
                let _ = writeln!(
                    f,
                    "{}",
                    serde_json::to_string(argv).unwrap_or_else(|_| "[]".into())
                );
            }
            return true;
        }
    }
    let Some(exe) = find_in_path(argv[0]) else {
        return false;
    };
    match Command::new(exe)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            reap_in_background(child);
            true
        }
        Err(_) => false,
    }
}

/// Wait for a detached child on a short-lived thread so it never lingers as a zombie while
/// the Fonts folder keeps running.
fn reap_in_background(mut child: std::process::Child) {
    let spawned = std::thread::Builder::new()
        .name("reap-child".into())
        .spawn(move || {
            let _ = child.wait();
        });
    // Thread creation failed: the child is reaped by init once this process exits.
    let _ = spawned;
}

pub fn run_external_cmd(argv: &[&str]) -> Option<(i32, String, String)> {
    if argv.is_empty() {
        return None;
    }
    let program: PathBuf = if env::var("NFUA_FONTMGR_LAUNCH_LOG")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        let base = Path::new(argv[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(argv[0]);
        let key: String = base
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
            .collect();
        let stand = env::var(format!("NFUA_FONTMGR_STANDIN_{key}")).ok()?;
        PathBuf::from(stand)
    } else {
        find_in_path(argv[0])?
    };

    let out = Command::new(program).args(&argv[1..]).output().ok()?;
    Some((
        out.status.code().unwrap_or(1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

pub fn cmd_list(args: &[String]) -> i32 {
    let faces = fontdb::all_faces();
    let fams = fontdb::build_families(&faces);
    let sorted = fontdb::sorted_families(&fams);
    if args.iter().any(|a| a == "--json") {
        let rows: Vec<Value> = sorted
            .iter()
            .map(|f| {
                json!({
                    "family": f.name,
                    "styles": f.styles(),
                    "user": f.user(),
                    "system": f.system(),
                    "hidden": f.hidden(),
                    "files": f.files(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
        return 0;
    }
    for f in &sorted {
        let where_str = if f.user() && !f.system() {
            "yours"
        } else if !f.user() {
            "system"
        } else {
            "system + yours"
        };
        let hid = if f.hidden() { "  (hidden)" } else { "" };
        println!("{}{hid}  [{}; {where_str}]", f.name, f.styles().join("; "));
    }
    0
}

pub fn cmd_install(args: &[String]) -> i32 {
    let replace = args.iter().any(|a| a == "--replace");
    let paths: Vec<PathBuf> = args
        .iter()
        .filter(|a| a.as_str() != "--replace")
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() {
        eprintln!("{APP}: --install needs font files or folders");
        return 2;
    }
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        eprintln!("{APP}: no such file: {}", missing.display());
        return 1;
    }
    let mut plans = fontdb::plan_install(&paths, None);
    if plans.is_empty() {
        eprintln!("{APP}: no font files there");
        return 1;
    }
    for pl in &mut plans {
        match pl.conflict {
            Some(Conflict::User) => {
                pl.decision = Some(if replace {
                    Decision::Replace
                } else {
                    Decision::Skip
                });
            }
            Some(Conflict::System) => {
                pl.decision = Some(if replace {
                    Decision::Install
                } else {
                    Decision::Skip
                });
            }
            _ => {}
        }
    }
    if let Err(e) = fontdb::install(&mut plans, true) {
        eprintln!("{APP}: {e}");
        return 1;
    }
    let mut rc = 0;
    for pl in &plans {
        let mut line = Map::new();
        line.insert("file".into(), json!(pl.src.to_string_lossy().into_owned()));
        line.insert("result".into(), json!(pl.result));
        line.insert("family".into(), json!(pl.family));
        line.insert(
            "to".into(),
            json!(pl.dest.as_ref().map(|p| p.to_string_lossy().into_owned())),
        );
        if pl.result.as_deref() == Some("skipped") {
            if let Some(ref c) = pl.conflict {
                let why = match c {
                    Conflict::User => {
                        "already installed (your fonts); --replace to replace it".to_string()
                    }
                    Conflict::System => {
                        "already installed (system font); --replace to add your copy".to_string()
                    }
                    Conflict::SelfFile => {
                        "already installed (this file is installed)".to_string()
                    }
                };
                line.insert("why".into(), json!(why));
                rc = 1;
            }
        }
        if let Some(ref err) = pl.error {
            line.insert("error".into(), json!(err));
            rc = 1;
        }
        println!(
            "{}",
            serde_json::to_string(&Value::Object(line)).unwrap_or_else(|_| "{}".into())
        );
    }
    let _ = ipc::ask(&socket_path(), "REFRESH", Duration::from_secs(3));
    rc
}

/// Decode `file://...` URI (including `%XX` bytes) to a local path.
pub fn decode_file_uri(raw: &str) -> PathBuf {
    let Some(rest) = raw.strip_prefix("file://") else {
        return PathBuf::from(raw);
    };
    let path_part = if let Some(after_host) = rest.strip_prefix("localhost/") {
        format!("/{after_host}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else if let Some(slash) = rest.find('/') {
        rest[slash..].to_string()
    } else {
        rest.to_string()
    };
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                decoded.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(decoded))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A launched helper (Character Map, …) is reaped once it exits instead of staying a zombie.
    #[test]
    fn launched_child_is_reaped() {
        let child = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        reap_in_background(child);
        let stat = format!("/proc/{pid}/stat");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            // Gone, or reused by an unrelated live process: either way no zombie of ours.
            let zombie = fs::read_to_string(&stat)
                .ok()
                .and_then(|s| s.rsplit_once(") ").map(|(_, r)| r.starts_with('Z')))
                .unwrap_or(false);
            if !zombie && !Path::new(&stat).exists() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "child {pid} left as a zombie");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn decode_file_uri_survives_malformed_input() {
        for raw in ["file://", "file://%", "file:///%4", "file:///%zz", "file://host", "file:///a%2", "%%%"] {
            let _ = decode_file_uri(raw);
        }
        assert_eq!(decode_file_uri("file:///a%2"), PathBuf::from("/a%2"));
        assert_eq!(decode_file_uri("file:///%zz"), PathBuf::from("/%zz"));
        // Invalid UTF-8 bytes stay raw path bytes instead of panicking.
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(decode_file_uri("file:///f%ff.ttf").as_os_str().as_bytes(), b"/f\xff.ttf");
    }
}
