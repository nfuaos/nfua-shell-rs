//! Icon families and looks mirroring `nfua_studio/iconlook.py` + `data/icon-families.json`.

use crate::store::SHORT;
use crate::userlayer::{self, ChoiceEntry};
use nfua_common_rs::assets;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const FILE: &str = "icon-families.json";
pub const PROBE: u32 = 48;

const BUILTIN_JSON: &str = r#"{
 "format": 1,
 "kind": "nfua-icon-families",
 "roots": ["/usr/share/nfua/icons"],
 "families": {
  "apps": {
   "title": "Apps & Admin Tools",
   "kind": "slots",
   "map": {
    "admin-accounts": "accounts.app", "admin-compmgmt": "compmgmt.app",
    "admin-diskmgmt": "diskmgmt.app", "admin-eventviewer": "eventviewer.app", "admin-firewall": "firewall.app",
    "admin-fontviewer": "fontmgr.app", "admin-msinfo": "msinfo.app", "admin-regedit": "regedit.app",
    "admin-services": "services.app", "admin-sharing": "sharing.app", "admin-sysprop": "sysprop.app",
    "admin-tasksched": "tasksched.app", "app-actioncenter": "actioncenter.app", "app-cad": "cad.app",
    "app-calculator": "calc.app", "app-clipboard": "clipboard.app", "app-gamemode": "gamemode.app",
    "app-notepad": "notepad.app", "app-paint": "paint.app", "app-photoviewer": "photoviewer.app",
    "app-run": "run.app", "app-search": "search.app", "app-settings": "settings.app", "app-snip": "snip.app",
    "app-taskmgr": "taskmgr.app", "nfua-shield": "symbol.admin-shield"
   },
   "variants": {
    "default": {"title": "The apps' own"},
    "base": {"title": "Base", "folder": "Apps & Admin Tools"},
    "blue": {"title": "Blue", "folder": "Apps & Admin Tools Blue"},
    "carbon": {"title": "Carbon", "folder": "Apps & Admin Tools Carbon"},
    "carbon-bezelless": {"title": "Carbon Bezelless", "folder": "Apps & Admin Tools Carbon Bezelless"},
    "carbon-unified": {"title": "Carbon Unified", "folder": "Apps & Admin Tools Carbon Unified"}
   }
  },
  "folders": {
   "title": "Folders",
   "kind": "key", "app": "nfua-explorer", "key": "folder_icons",
   "variants": {"classic": {"title": "Classic", "value": "classic"}, "esports": {"title": "Esports", "value": "esports"}}
  },
  "startcats": {
   "title": "Start menu categories",
   "kind": "key", "app": "nfua-startmenu", "key": "category_icons",
   "variants": {"nfua": {"title": "NFUA", "value": "nfua"}, "multi": {"title": "Multi", "value": "multi"}}
  },
  "settings": {
   "title": "Settings icons",
   "kind": "key", "app": "nfua-settings", "key": "icon_style",
   "variants": {"line": {"title": "Settings (line)", "value": "line"}, "sharp": {"title": "Settings Sharp", "value": "sharp"}}
  },
  "startbutton": {
   "title": "Start button colours",
   "kind": "key", "app": "nfua-taskbar", "key": "start.logo_colours",
   "variants": {"mono": {"title": "Mono", "value": "mono"}, "esports": {"title": "Esports", "value": "esports"},
                "ua-dual": {"title": "Ukraine, two colours", "value": "ua-dual"},
                "ua-left-flag": {"title": "Ukraine, flag on the left", "value": "ua-left-flag"}}
  }
 },
 "looks": {}
}"#;

#[derive(Debug, Clone)]
pub struct FamilyVariant {
    pub id: String,
    pub title: String,
    pub folder: Option<String>,
    pub value: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct Family {
    pub id: String,
    pub title: String,
    pub kind: String, // "slots" | "key"
    pub app: Option<String>,
    pub key: Option<String>,
    pub map: BTreeMap<String, String>,
    pub variants: Vec<FamilyVariant>,
}

#[derive(Debug, Clone)]
pub struct IconFamiliesData {
    pub families: Vec<Family>,
    pub looks: BTreeMap<String, BTreeMap<String, String>>,
    pub roots: Vec<String>,
    pub problems: Vec<String>,
}

pub fn user_file() -> PathBuf {
    paths::app_dir(XdgKind::Data, SHORT)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join(SHORT))
        .join(FILE)
}

fn parse_families_obj(val: &Value, label: &str) -> (Option<Map<String, Value>>, Vec<String>) {
    let Some(obj) = val.as_object() else {
        return (
            None,
            vec![format!("{label} is not an icon families file of format 1")],
        );
    };
    if obj.get("format").and_then(Value::as_i64) != Some(1)
        || !obj
            .get("families")
            .map(Value::is_object)
            .unwrap_or(true)
    {
        return (
            None,
            vec![format!("{label} is not an icon families file of format 1")],
        );
    }
    (Some(obj.clone()), Vec::new())
}

fn build_family(fid: &str, obj: &Value) -> Result<Family, Vec<String>> {
    let mut bad = Vec::new();
    let Some(f) = obj.as_object() else {
        return Err(vec![format!("{fid}: must be an object")]);
    };
    let kind = f
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind != "slots" && kind != "key" {
        bad.push(format!("{fid}: kind must be slots or key"));
    }
    let Some(vs_obj) = f.get("variants").and_then(Value::as_object).filter(|m| !m.is_empty()) else {
        bad.push(format!("{fid}: needs variants"));
        return Err(bad);
    };
    let mut map = BTreeMap::new();
    let mut variants = Vec::new();
    if kind == "slots" {
        match f.get("map").and_then(Value::as_object) {
            Some(m) if !m.is_empty() && m.values().all(Value::is_string) => {
                for (k, v) in m {
                    if let Some(s) = v.as_str() {
                        map.insert(k.clone(), s.to_string());
                    }
                }
            }
            _ => bad.push(format!("{fid}: needs a map of set names to slot ids")),
        }
        for (vid, vv) in vs_obj {
            let Some(vo) = vv.as_object() else {
                bad.push(format!("{fid}/{vid}: variant must be an object"));
                continue;
            };
            if let Some(fld) = vo.get("folder") {
                if !fld.is_string() {
                    bad.push(format!("{fid}/{vid}: folder must be text"));
                    continue;
                }
            }
            variants.push(FamilyVariant {
                id: vid.clone(),
                title: vo
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(vid)
                    .to_string(),
                folder: vo.get("folder").and_then(Value::as_str).map(String::from),
                value: None,
            });
        }
    } else if kind == "key" {
        if f.get("app").and_then(Value::as_str).is_none()
            || f.get("key").and_then(Value::as_str).is_none()
        {
            bad.push(format!("{fid}: needs app and key"));
        }
        for (vid, vv) in vs_obj {
            let Some(vo) = vv.as_object() else {
                bad.push(format!("{fid}/{vid}: needs a value"));
                continue;
            };
            let Some(val) = vo.get("value") else {
                bad.push(format!("{fid}/{vid}: needs a value"));
                continue;
            };
            variants.push(FamilyVariant {
                id: vid.clone(),
                title: vo
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(vid)
                    .to_string(),
                folder: None,
                value: Some(val.clone()),
            });
        }
    }
    if !bad.is_empty() {
        return Err(bad);
    }
    // Preserve natural display order (putting "default" and "mono" first like Python dict order)
    variants.sort_by_key(|v| match (fid, v.id.as_str()) {
        ("apps", "default") => 0,
        ("apps", "base") => 1,
        ("apps", "blue") => 2,
        ("apps", "carbon") => 3,
        ("apps", "carbon-bezelless") => 4,
        ("apps", "carbon-unified") => 5,
        ("folders", "classic") => 0,
        ("folders", "esports") => 1,
        ("startcats", "nfua") => 0,
        ("startcats", "multi") => 1,
        ("settings", "line") => 0,
        ("settings", "sharp") => 1,
        ("startbutton", "mono") => 0,
        ("startbutton", "esports") => 1,
        ("startbutton", "ua-dual") => 2,
        ("startbutton", "ua-left-flag") => 3,
        (_, "default") => 0,
        _ => 100,
    });
    Ok(Family {
        id: fid.to_string(),
        title: f
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(fid)
            .to_string(),
        kind,
        app: f.get("app").and_then(Value::as_str).map(String::from),
        key: f.get("key").and_then(Value::as_str).map(String::from),
        map,
        variants,
    })
}

pub fn load() -> IconFamiliesData {
    let mut problems = Vec::new();
    let base_val: Value = serde_json::from_str(BUILTIN_JSON).unwrap_or_else(|_| json!({}));
    let (base_opt, p0) = parse_families_obj(&base_val, "builtin");
    problems.extend(p0);
    let base = base_opt.unwrap_or_default();

    let mut fam_raw: Vec<(String, Value)> = Vec::new();
    let mut fam_index: BTreeMap<String, usize> = BTreeMap::new();
    if let Some(fams) = base.get("families").and_then(Value::as_object) {
        // Keep canonical display order for built-in families
        let canonical = ["apps", "folders", "startcats", "settings", "startbutton"];
        for &cid in &canonical {
            if let Some(v) = fams.get(cid) {
                fam_index.insert(cid.to_string(), fam_raw.len());
                fam_raw.push((cid.to_string(), v.clone()));
            }
        }
        for (k, v) in fams {
            if !fam_index.contains_key(k) {
                fam_index.insert(k.clone(), fam_raw.len());
                fam_raw.push((k.clone(), v.clone()));
            }
        }
    }

    let mut roots: Vec<String> = base
        .get("roots")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let mut looks: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    let uf = user_file();
    if uf.exists() {
        match fs::read_to_string(&uf) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(val) => {
                    let (mine_opt, more) = parse_families_obj(&val, &uf.to_string_lossy());
                    problems.extend(more);
                    if let Some(mine) = mine_opt {
                        if let Some(mr) = mine.get("roots").and_then(Value::as_array) {
                            let mut new_roots: Vec<String> = mr
                                .iter()
                                .filter_map(Value::as_str)
                                .map(String::from)
                                .collect();
                            new_roots.extend(roots);
                            roots = new_roots;
                        }
                        if let Some(mf) = mine.get("families").and_then(Value::as_object) {
                            for (k, v) in mf {
                                if let Some(&idx) = fam_index.get(k) {
                                    fam_raw[idx].1 = v.clone();
                                } else {
                                    fam_index.insert(k.clone(), fam_raw.len());
                                    fam_raw.push((k.clone(), v.clone()));
                                }
                            }
                        }
                        if let Some(ml) = mine.get("looks").and_then(Value::as_object) {
                            for (lname, lval) in ml {
                                if let Some(lo) = lval.as_object() {
                                    let mut map = BTreeMap::new();
                                    for (fk, fv) in lo {
                                        if let Some(s) = fv.as_str() {
                                            map.insert(fk.clone(), s.to_string());
                                        }
                                    }
                                    looks.insert(lname.clone(), map);
                                }
                            }
                        }
                    }
                }
                Err(e) => problems.push(format!("{} cannot be read ({e})", uf.display())),
            },
            Err(e) => problems.push(format!("{} cannot be read ({e})", uf.display())),
        }
    }

    let mut families = Vec::new();
    for (fid, v) in fam_raw {
        match build_family(&fid, &v) {
            Ok(f) => families.push(f),
            Err(errs) => problems.extend(errs),
        }
    }

    IconFamiliesData {
        families,
        looks,
        roots,
        problems,
    }
}

pub fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else if s == "~" {
        paths::home_dir()
    } else {
        PathBuf::from(s)
    }
}

pub fn all_roots(data: &IconFamiliesData) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = data.roots.iter().map(|r| expand_tilde(r)).collect();
    out.extend(assets::source_roots());
    out
}

pub fn variant_folder(data: &IconFamiliesData, fam: &Family, vid: &str) -> Option<PathBuf> {
    let v = fam.variants.iter().find(|v| v.id == vid)?;
    let fld = v.folder.as_deref()?;
    let p = expand_tilde(fld);
    if p.is_absolute() {
        return if p.is_dir() {
            Some(fs::canonicalize(&p).unwrap_or(p))
        } else {
            None
        };
    }
    for r in all_roots(data) {
        let cand = r.join(&p);
        if cand.is_dir() {
            return Some(fs::canonicalize(&cand).unwrap_or(cand));
        }
    }
    None
}

fn portable_source(folder_path: &Path, name: &str) -> String {
    for r in assets::source_roots() {
        if let Ok(rr) = fs::canonicalize(&r) {
            if let Ok(rel) = folder_path.strip_prefix(&rr) {
                return rel.join(name).to_string_lossy().to_string();
            }
        }
    }
    folder_path.join(name).to_string_lossy().to_string()
}

pub type SlotChangePlan = (BTreeMap<String, Option<ChoiceEntry>>, Vec<String>);

pub fn slot_changes(
    data: &IconFamiliesData,
    fam: &Family,
    vid: &str,
) -> Result<SlotChangePlan, String> {
    let Some(v) = fam.variants.iter().find(|v| v.id == vid) else {
        return Err(format!("{} has no variant '{}'", fam.id, vid));
    };
    if v.folder.is_none() {
        let mut out = BTreeMap::new();
        for sid in fam.map.values() {
            out.insert(sid.clone(), None);
        }
        return Ok((out, Vec::new()));
    }
    let Some(f) = variant_folder(data, fam, vid) else {
        return Err(format!(
            "the set folder of {} / {} is not there ({})",
            fam.title,
            v.title,
            v.folder.as_deref().unwrap_or("")
        ));
    };
    let mut out = BTreeMap::new();
    let mut missing = Vec::new();
    for (name, sid) in &fam.map {
        if userlayer::find_in_source(&f.join(name), PROBE, false).is_some() {
            out.insert(
                sid.clone(),
                Some(ChoiceEntry {
                    source: portable_source(&f, name),
                    tint: None,
                }),
            );
        } else {
            missing.push(name.clone());
            out.insert(sid.clone(), None);
        }
    }
    Ok((out, missing))
}

fn source_folder(source: &str) -> Option<PathBuf> {
    for cand in userlayer::source_candidates(source) {
        if let Some(d) = cand.parent() {
            if d.is_dir() {
                return Some(fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()));
            }
        }
    }
    None
}

pub fn current_slots(
    data: &IconFamiliesData,
    fam: &Family,
    choices: &BTreeMap<String, ChoiceEntry>,
) -> Option<String> {
    let mut chosen = Vec::new();
    for sid in fam.map.values() {
        if let Some(c) = choices.get(sid) {
            chosen.push(c);
        }
    }
    if chosen.is_empty() {
        return if fam.variants.iter().any(|v| v.folder.is_none()) {
            Some("default".to_string())
        } else {
            None
        };
    }
    let mut dirs: HashSet<Option<PathBuf>> = HashSet::new();
    for e in chosen {
        dirs.insert(source_folder(&e.source));
    }
    if dirs.len() != 1 {
        return None;
    }
    let d = dirs.into_iter().next().flatten()?;
    for v in &fam.variants {
        if v.folder.is_some() && variant_folder(data, fam, &v.id).as_ref() == Some(&d) {
            return Some(v.id.clone());
        }
    }
    None
}

pub fn listing(current: Option<&BTreeMap<String, Option<String>>>) -> Value {
    let data = load();
    let mut fams = Vec::new();
    for fam in &data.families {
        let mut vs = Vec::new();
        for v in &fam.variants {
            let mut row = Map::new();
            row.insert("id".into(), json!(v.id));
            row.insert("title".into(), json!(v.title));
            if fam.kind == "slots" {
                let avail = v.folder.is_none() || variant_folder(&data, fam, &v.id).is_some();
                row.insert("available".into(), json!(avail));
            } else if let Some(val) = &v.value {
                row.insert("value".into(), val.clone());
            }
            vs.push(Value::Object(row));
        }
        let mut fo = Map::new();
        fo.insert("id".into(), json!(fam.id));
        fo.insert("title".into(), json!(fam.title));
        fo.insert("kind".into(), json!(fam.kind));
        fo.insert("variants".into(), Value::Array(vs));
        if fam.kind == "key" {
            if let Some(a) = &fam.app {
                fo.insert("app".into(), json!(a));
            }
            if let Some(k) = &fam.key {
                fo.insert("key".into(), json!(k));
            }
        } else {
            fo.insert("slots".into(), json!(fam.map.len()));
        }
        if let Some(cur) = current {
            if let Some(cv) = cur.get(&fam.id) {
                fo.insert(
                    "current".into(),
                    cv.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
                );
            }
        }
        fams.push(Value::Object(fo));
    }
    json!({
        "families": fams,
        "looks": data.looks,
        "file": user_file().to_string_lossy(),
        "problems": data.problems,
    })
}
