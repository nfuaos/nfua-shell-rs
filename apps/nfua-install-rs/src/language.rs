//! System locale & language support management (`locales.py` + `language.py` parity).
//!
//! Supports `--language list | add LOCALE | remove LOCALE [--plan|--run] [--accept-remove A,B] [--json|--json-progress]`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::aptplan::{self, PlanRequest};
use crate::deb;
use crate::dpkg::{self, InstalledPkg};

const SUPPORTED_PATH: &str = "/usr/share/i18n/SUPPORTED";
const DEFAULT_LOCALE_PATH: &str = "/etc/default/locale";
const SUPPORTED_D_PATH: &str = "/var/lib/locales/supported.d";
const ACCOUNTS_PATH: &str = "/var/lib/AccountsService/users";
const NEVER_LOCALES: &[&str] = &["C", "POSIX", "C.UTF-8", "C.utf8"];

fn root_join(root: Option<&Path>, abs: &str) -> PathBuf {
    match root {
        Some(r) if !r.as_os_str().is_empty() => r.join(abs.trim_start_matches('/')),
        _ => dpkg::root_path(abs),
    }
}

pub fn valid_locale_syntax(name: &str) -> bool {
    if name.is_empty() || NEVER_LOCALES.contains(&name) {
        return false;
    }
    let (main, modifier) = match name.split_once('@') {
        Some((m, md)) => (m, Some(md)),
        None => (name, None),
    };
    if let Some(md) = modifier {
        if md.is_empty() || !md.bytes().all(|b| b.is_ascii_lowercase()) {
            return false;
        }
    }
    let (lang_region, charset) = match main.split_once('.') {
        Some((lr, cs)) => (lr, Some(cs)),
        None => (main, None),
    };
    if let Some(cs) = charset {
        if cs != "UTF-8" && cs != "utf8" {
            return false;
        }
    }
    let (lang, region) = match lang_region.split_once('_') {
        Some((l, r)) => (l, Some(r)),
        None => (lang_region, None),
    };
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    if let Some(r) = region {
        if r.len() != 2 || !r.bytes().all(|b| b.is_ascii_uppercase()) {
            return false;
        }
    }
    true
}

pub fn supported_locales(root: Option<&Path>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Ok(raw) = fs::read_to_string(root_join(root, SUPPORTED_PATH)) {
        for line in raw.lines() {
            let mut it = line.split_whitespace();
            if let (Some(name), Some(cs), None) = (it.next(), it.next(), it.next()) {
                if cs == "UTF-8" {
                    out.insert(name.to_string());
                }
            }
        }
    }
    out
}

pub fn normalize_locale(name: &str, root: Option<&Path>) -> Result<String, String> {
    if !valid_locale_syntax(name) {
        return Err(format!("not a locale name: {name:?}"));
    }
    let sup = supported_locales(root);
    let (base_raw, rest_raw) = match name.split_once('.') {
        Some((b, r)) => (b, r),
        None => (name, ""),
    };
    let (base, mut modifier) = match base_raw.split_once('@') {
        Some((b, m)) => (b, m),
        None => (base_raw, ""),
    };
    if let Some((_, m)) = rest_raw.split_once('@') {
        modifier = m;
    }
    let mod_str = if modifier.is_empty() {
        String::new()
    } else {
        format!("@{modifier}")
    };
    for cand in [
        name.to_string(),
        format!("{base}.UTF-8{mod_str}"),
        format!("{base}{mod_str}"),
    ] {
        if sup.contains(&cand) {
            return Ok(cand);
        }
    }
    Err(format!("{name} is not a locale this system can generate"))
}

pub fn locale_language(name: &str) -> &str {
    name.split(['_', '.', '@']).next().unwrap_or(name)
}

pub fn generated_locales(root: Option<&Path>) -> Vec<String> {
    let Ok(out) = Command::new("locale")
        .arg("-a")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut set = BTreeSet::new();
    for tok in text.split_whitespace() {
        if NEVER_LOCALES.contains(&tok) {
            continue;
        }
        if let Ok(norm) = normalize_locale(tok, root) {
            set.insert(norm);
        } else if tok.ends_with(".utf8") {
            set.insert(tok.replace(".utf8", ".UTF-8"));
        }
    }
    set.into_iter().collect()
}

fn read_kv_file(path: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(raw) = fs::read_to_string(path) {
        for line in raw.lines() {
            if let Some((k, v)) = line.trim().split_once('=') {
                out.push((k.trim().to_string(), v.trim().trim_matches('"').to_string()));
            }
        }
    }
    out
}

pub fn in_use_locales(root: Option<&Path>) -> BTreeMap<String, Vec<String>> {
    let mut use_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut add = |val: &str, where_str: String| {
        for item in val.split([':', ' ', '\t']) {
            let item = item.trim();
            if item.is_empty() || NEVER_LOCALES.contains(&item) {
                continue;
            }
            let key = normalize_locale(item, root)
                .unwrap_or_else(|_| item.replace(".utf8", ".UTF-8"));
            use_map.entry(key).or_default().push(where_str.clone());
        }
    };
    for (k, v) in read_kv_file(&root_join(root, DEFAULT_LOCALE_PATH)) {
        if k.starts_with("LC_") || k == "LANG" || k == "LANGUAGE" {
            add(&v, format!("{k} in {DEFAULT_LOCALE_PATH}"));
        }
    }
    if let Ok(rd) = fs::read_dir(root_join(root, ACCOUNTS_PATH)) {
        for entry in rd.flatten() {
            let user = entry.file_name().to_string_lossy().into_owned();
            for (k, v) in read_kv_file(&entry.path()) {
                if k == "Language" || k == "FormatsLocale" {
                    add(&v, format!("{k} of {user}"));
                }
            }
        }
    }
    for k in [
        "LANG",
        "LC_ALL",
        "LC_MESSAGES",
        "LC_TIME",
        "LC_NUMERIC",
        "LC_MONETARY",
        "LC_CTYPE",
        "LANGUAGE",
    ] {
        if let Ok(val) = env::var(k) {
            add(&val, format!("{k} of this session"));
        }
    }
    use_map
}

fn font_packages_for_lang(lang: &str) -> &'static [&'static str] {
    match lang {
        "ja" | "zh" | "ko" => &["fonts-noto-cjk"],
        "th" => &["fonts-thai-tlwg"],
        "ar" | "fa" | "he" | "hi" | "bn" | "ta" | "te" | "km" | "am" | "ka" | "hy" => {
            &["fonts-noto-core"]
        }
        _ => &[],
    }
}

pub fn support_packages(name: &str, installed_too: bool) -> (Vec<String>, &'static str) {
    let lang = locale_language(name);
    let mut cmd = Command::new("check-language-support");
    cmd.args(["-l", lang]);
    if installed_too {
        cmd.arg("--show-installed");
    }
    if let Ok(out) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let mut set = BTreeSet::new();
            for tok in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                set.insert(tok.to_string());
            }
            return (set.into_iter().collect(), "check-language-support");
        }
    }
    let mut set = BTreeSet::new();
    set.insert(format!("language-pack-{lang}"));
    set.insert(format!("hunspell-{lang}"));
    for &f in font_packages_for_lang(lang) {
        set.insert(f.to_string());
    }
    (set.into_iter().collect(), "mapping")
}

fn in_supported_d(name: &str, root: Option<&Path>) -> Vec<String> {
    let mut hits = Vec::new();
    if let Ok(rd) = fs::read_dir(root_join(root, SUPPORTED_D_PATH)) {
        for entry in rd.flatten() {
            if let Ok(raw) = fs::read_to_string(entry.path()) {
                if raw
                    .lines()
                    .any(|l| l.split_whitespace().next() == Some(name))
                {
                    hits.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    hits.sort();
    hits
}

pub fn state_json(root: Option<&Path>) -> Value {
    let gen = generated_locales(root);
    let in_use = in_use_locales(root);
    let sup: Vec<String> = supported_locales(root).into_iter().collect();
    json!({
        "generated": gen,
        "in_use": in_use,
        "supported": sup,
        "read_only": aptplan::automation_refusal().is_some(),
    })
}

pub fn plan_language(
    op: &str,
    locale: &str,
    root: Option<&Path>,
    inst: &HashMap<String, InstalledPkg>,
) -> Result<Value, String> {
    let name = normalize_locale(locale, root)?;
    let gen = generated_locales(root);
    let is_gen = gen.iter().any(|g| g == &name);
    let mut packages = Vec::new();
    let mut source: Option<&str> = None;

    if op == "add" {
        let (cands, src) = support_packages(&name, false);
        source = Some(src);
        let wanted: HashSet<String> = cands.iter().cloned().collect();
        let known = dpkg::lookup_apt_packages(&wanted, inst);
        for p in cands {
            if known.contains_key(&p) && !inst.contains_key(&p) {
                packages.push(p);
            }
        }
    } else if op == "remove" {
        let use_map = in_use_locales(root);
        if let Some(wheres) = use_map.get(&name) {
            let preview: Vec<&str> = wheres.iter().take(3).map(String::as_str).collect();
            return Ok(json!({
                "op": op,
                "locale": name,
                "generated": is_gen,
                "packages": [],
                "source": Value::Null,
                "red": [],
                "apt": Value::Null,
                "nothing": false,
                "problem": format!("{name} is in use ({}); it is never removed", preview.join("; ")),
                "kind": "InUse",
            }));
        }
        let lang = locale_language(&name);
        let has_sibling = gen.iter().any(|g| g != &name && locale_language(g) == lang);
        if !has_sibling {
            let (cands, src) = support_packages(&name, true);
            source = Some(src);
            for p in cands {
                if inst.contains_key(&p) && aptplan::critical_packages([p.as_str()]).is_empty() {
                    packages.push(p);
                }
            }
        }
        let packs = in_supported_d(&name, root);
        if !packs.is_empty() && packages.is_empty() {
            return Ok(json!({
                "op": op,
                "locale": name,
                "generated": is_gen,
                "packages": [],
                "source": source,
                "red": [],
                "apt": Value::Null,
                "nothing": false,
                "problem": format!(
                    "{name} comes with a language pack's own list ({}) and other {lang} locales keep that pack; remove the whole language instead",
                    packs.join(", ")
                ),
                "kind": "Invalid",
            }));
        }
    } else {
        return Err(format!("unknown language operation {op:?}"));
    }

    let mut apt_val = Value::Null;
    let mut red_val: Vec<Value> = Vec::new();
    let mut problem: Option<String> = None;
    let mut kind: Option<&str> = None;
    if !packages.is_empty() {
        let req = PlanRequest {
            op: if op == "add" { "install" } else { "remove" }.to_string(),
            packages: packages.clone(),
            ..Default::default()
        };
        let p = aptplan::simulate(&req);
        let red = aptplan::red_lines(&p);
        red_val = red.iter().map(|(k, n, v)| json!([k, n, v])).collect();
        apt_val = json!({
            "install": p.install.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
            "remove": p.remove.iter().map(|e| json!({"name": e.name, "version": e.version})).collect::<Vec<_>>(),
            "errors": p.errors,
            "ok": p.ok,
        });
        if !p.ok {
            problem = Some(if p.errors.is_empty() {
                "apt-get could not plan this".to_string()
            } else {
                p.errors.join("; ")
            });
            kind = Some("Failed");
        }
    }
    let nothing = packages.is_empty() && ((op == "add") == is_gen);
    Ok(json!({
        "op": op,
        "locale": name,
        "generated": is_gen,
        "packages": packages,
        "source": source,
        "red": red_val,
        "apt": apt_val,
        "nothing": nothing,
        "problem": problem,
        "kind": kind,
    }))
}

pub fn run_language_cli(argv: &[String]) -> i32 {
    let want_json = argv
        .iter()
        .any(|a| a == "--json" || a == "--json-progress");
    let mut accept_remove: Vec<String> = Vec::new();
    let mut plan_only = false;
    let mut pos: Vec<String> = Vec::new();

    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--json" | "--json-progress" | "--run" => {}
            "--plan" => plan_only = true,
            "--accept-remove" => {
                if let Some(v) = argv.get(i + 1) {
                    for tok in v.split([',', ' ', '\t']) {
                        if !tok.is_empty() {
                            accept_remove.push(tok.to_string());
                        }
                    }
                    i += 1;
                }
            }
            "--help" | "-h" => {
                println!(
                    "Usage:\n  nfua-install --language list [--json]\n  nfua-install --language add LOCALE [--plan|--run] [--json-progress]\n  nfua-install --language remove LOCALE [--plan|--run] [--accept-remove A,B] [--json-progress]"
                );
                return 0;
            }
            other if other.starts_with('-') => {
                eprintln!("nfua-install --language: unknown flag {other}");
                return 2;
            }
            other => pos.push(other.to_string()),
        }
        i += 1;
    }

    if pos.len() == 1 && pos[0] == "list" {
        let st = state_json(None);
        if want_json {
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
        } else if let Some(arr) = st["generated"].as_array() {
            let in_use = st["in_use"].as_object();
            for g in arr.iter().filter_map(Value::as_str) {
                if let Some(wheres) = in_use.and_then(|m| m.get(g)).and_then(Value::as_array) {
                    let list: Vec<&str> = wheres.iter().filter_map(Value::as_str).collect();
                    println!("{g:<20}  in use: {}", list.join("; "));
                } else {
                    println!("{g}");
                }
            }
        }
        return 0;
    }

    if pos.len() != 2 || !matches!(pos[0].as_str(), "add" | "remove") {
        eprintln!("nfua-install --language: expected `list`, `add LOCALE`, or `remove LOCALE`");
        return 2;
    }
    let op = pos[0].as_str();
    let inst = dpkg::installed_packages();
    let p = match plan_language(op, &pos[1], None, &inst) {
        Ok(v) => v,
        Err(e) => {
            if want_json {
                println!("{}", json!({"phase": "error", "message": e, "kind": "Invalid"}));
            } else {
                eprintln!("nfua-install --language: {e}");
            }
            return 2;
        }
    };

    if let Some(prob) = p["problem"].as_str() {
        let k = p["kind"].as_str().unwrap_or("Failed");
        if want_json {
            println!("{}", json!({"phase": "error", "message": prob, "kind": k, "plan": p}));
        } else {
            eprintln!("nfua-install --language: {prob}");
        }
        return if matches!(k, "InUse" | "Invalid") { 4 } else { 1 };
    }

    if plan_only {
        if want_json {
            println!("{}", json!({"phase": "done", "ok": true, "message": "Plan only: nothing was changed", "plan": p}));
        } else {
            println!("Plan only: {} {} ({} package(s))", op, p["locale"].as_str().unwrap_or(""), p["packages"].as_array().map(|a| a.len()).unwrap_or(0));
        }
        return 0;
    }
    if p["nothing"].as_bool().unwrap_or(false) {
        if want_json {
            println!("{}", json!({"phase": "done", "ok": true, "nothing": true, "message": "Nothing to do", "plan": p}));
        } else {
            println!("Nothing to do");
        }
        return 0;
    }

    let red = p["red"].as_array().cloned().unwrap_or_default();
    let rm: Vec<String> = red
        .iter()
        .filter(|r| matches!(r.get(0).and_then(Value::as_str), Some("remove" | "purge")))
        .filter_map(|r| r.get(1).and_then(Value::as_str).map(String::from))
        .collect();
    let unacc_rm: Vec<String> = rm
        .iter()
        .filter(|n| !accept_remove.contains(n))
        .cloned()
        .collect();
    if !unacc_rm.is_empty() {
        if want_json {
            println!(
                "{}",
                json!({
                    "phase": "confirm",
                    "kind": "NeedsConfirmation",
                    "message": "These packages will be removed; confirm them first",
                    "unaccepted": {"remove": unacc_rm, "downgrade": []},
                    "red": red,
                    "plan": p,
                })
            );
        } else {
            eprintln!("nfua-install --language: confirm removals first: {}", unacc_rm.join(", "));
        }
        return 3;
    }

    if let Some(why) = aptplan::automation_refusal() {
        if want_json {
            println!("{}", json!({"phase": "error", "kind": "AutomationSession", "message": why}));
        } else {
            eprintln!("nfua-install --language: {why}");
        }
        return 4;
    }

    let tok = deb::new_token();
    let req = json!({
        "token": tok,
        "op": op,
        "locale": p["locale"],
        "packages": p["packages"],
        "accept": {
            "remove": rm,
            "downgrade": [],
        }
    });
    match deb::call_helper_method("Language", &req) {
        Ok(res) => {
            let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(true);
            if want_json {
                println!("{}", json!({"phase": "done", "ok": ok, "locale": p["locale"], "result": res}));
            } else {
                println!("{} {}: {}", op, p["locale"].as_str().unwrap_or(""), if ok { "done" } else { "failed" });
            }
            if ok { 0 } else { 1 }
        }
        Err(e) => {
            if want_json {
                println!("{}", json!({"phase": "error", "message": e}));
            } else {
                eprintln!("nfua-install --language: {e}");
            }
            1
        }
    }
}
