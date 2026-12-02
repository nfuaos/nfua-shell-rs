//! Icon packs (export, plan import, apply import) mirroring `nfua_studio/packs.py`.

use crate::catalog::Catalog;
use crate::gate;
use crate::picture::{self, IconRef, SET_SUBS};
use crate::store::{self, format_date_today, format_timestamp_now};
use crate::userlayer::{self, ChoiceEntry};
use crate::zipio;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const LIST_NAME: &str = "nfua-icon-pack.json";
pub const KIND: &str = "nfua-icon-pack";
pub const FORMAT: i64 = 1;

pub fn icon_of_source(source: &str) -> Option<IconRef> {
    for cand in userlayer::source_candidates(source) {
        if cand.is_file() {
            return Some(picture::locate(&cand));
        }
        let Some(folder) = cand.parent() else {
            continue;
        };
        let Some(name) = cand.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !folder.is_dir() || name.is_empty() {
            continue;
        }
        let layout = if SET_SUBS.iter().any(|s| folder.join(s).is_dir()) {
            "set"
        } else {
            "plain"
        };
        let ic = IconRef {
            folder: folder.to_path_buf(),
            name: name.to_string(),
            layout: layout.to_string(),
        };
        if !ic.files().is_empty() {
            return Some(ic);
        }
    }
    None
}

fn safe_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn inside_root(path: &Path, root: &Path) -> bool {
    let Ok(rp) = fs::canonicalize(path) else {
        return false;
    };
    let Ok(rr) = fs::canonicalize(root) else {
        return false;
    };
    rp == rr || rp.starts_with(&rr)
}

fn collect_files_recursive(root: &Path, cur: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_files_recursive(root, &p, out)?;
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&p).map_err(|e| e.to_string())?;
            out.push((rel, bytes));
        }
    }
    Ok(())
}

/// Export chosen icons as a folder or `.zip` archive.
pub fn export_pack(
    dest: &Path,
    name: &str,
    author: &str,
    choices_opt: Option<&BTreeMap<String, ChoiceEntry>>,
) -> Result<Value, String> {
    let owned;
    let choices = match choices_opt {
        Some(c) => c,
        None => {
            owned = userlayer::user_choices();
            &owned
        }
    };
    let as_zip = dest
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".zip");
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("cannot create parent folder: {e}"))?;
    let work = parent.join(format!(
        ".pack-{}-{}",
        std::process::id(),
        format_timestamp_now()
    ));
    fs::create_dir_all(&work).map_err(|e| format!("cannot create staging folder: {e}"))?;

    let result = (|| -> Result<Value, String> {
        let mut listing = Map::new();
        let mut missing: Vec<String> = Vec::new();

        for (sid, ch) in choices {
            let Some(ic) = icon_of_source(&ch.source) else {
                missing.push(sid.clone());
                continue;
            };
            let sub = format!("icons/{}", safe_name(sid));
            for (kind, _, p) in ic.files() {
                let fname = p.file_name().unwrap_or_default().to_string_lossy();
                let rel = if ic.layout == "set" {
                    let sub_folder = if kind == "png" {
                        p.parent()
                            .and_then(|d| d.file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string()
                    } else {
                        kind
                    };
                    format!("{sub}/{sub_folder}/{fname}")
                } else {
                    format!("{sub}/{fname}")
                };
                let target = work.join(&rel);
                if let Some(tp) = target.parent() {
                    fs::create_dir_all(tp).map_err(|e| e.to_string())?;
                }
                fs::copy(&p, &target).map_err(|e| e.to_string())?;
            }
            let mut entry = Map::new();
            entry.insert("icon".into(), json!(format!("{sub}/{}", ic.name)));
            if let Some(t) = ch.tint {
                entry.insert("tint".into(), json!(t));
            }
            listing.insert(sid.clone(), Value::Object(entry));
        }

        let pack_json = json!({
            "format": FORMAT,
            "kind": KIND,
            "name": name,
            "author": author,
            "made": format_date_today(),
            "slots": listing,
        });
        let text = serde_json::to_string_pretty(&pack_json).map_err(|e| e.to_string())? + "\n";
        fs::write(work.join(LIST_NAME), text).map_err(|e| e.to_string())?;

        if as_zip {
            let mut items = Vec::new();
            collect_files_recursive(&work, &work, &mut items)?;
            zipio::write_zip(dest, &items)?;
        } else {
            if dest.exists() {
                if !dest.is_dir() || fs::read_dir(dest).map(|mut r| r.next().is_some()).unwrap_or(true) {
                    return Err(format!("{} already exists and is not an empty folder", dest.display()));
                }
                let _ = fs::remove_dir(dest);
            }
            fs::rename(&work, dest).map_err(|e| format!("cannot move pack folder: {e}"))?;
        }

        Ok(json!({
            "path": dest.to_string_lossy(),
            "slots": listing.len(),
            "missing": missing,
        }))
    })();

    if work.is_dir() {
        let _ = fs::remove_dir_all(&work);
    }
    result
}

#[derive(Debug, Clone)]
pub struct PlanRow {
    pub slot: String,
    pub known: bool,
    pub level: String,
    pub messages: Vec<String>,
    pub tint: Option<bool>,
    pub icon: Option<IconRef>,
}

#[derive(Debug)]
pub struct ImportPlan {
    pub path: PathBuf,
    pub name: String,
    pub author: String,
    pub rows: Vec<PlanRow>,
    pub temp: Option<PathBuf>,
}

impl ImportPlan {
    pub fn usable(&self) -> Vec<&PlanRow> {
        self.rows
            .iter()
            .filter(|r| r.known && r.level != "error" && r.icon.is_some())
            .collect()
    }

    pub fn as_dict(&self) -> Value {
        let slots: Vec<Value> = self
            .rows
            .iter()
            .map(|r| {
                json!({
                    "slot": r.slot,
                    "known": r.known,
                    "level": r.level,
                    "messages": r.messages,
                    "tint": r.tint,
                })
            })
            .collect();
        json!({
            "pack": self.name,
            "author": self.author,
            "path": self.path.to_string_lossy(),
            "slots": slots,
            "usable": self.usable().len(),
        })
    }

    pub fn close(&mut self) {
        if let Some(t) = self.temp.take() {
            let _ = fs::remove_dir_all(t);
        }
    }
}

impl Drop for ImportPlan {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn plan_import(path: &Path, cat: &Catalog) -> Result<ImportPlan, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut temp: Option<PathBuf> = None;
    let root = if abs.is_file()
        && (abs
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".zip")
            || zipio::is_zip_file(&abs))
    {
        let tdir = std::env::temp_dir().join(format!(
            "nfua-studio-unzip-{}-{}",
            std::process::id(),
            format_timestamp_now()
        ));
        match zipio::safe_unzip(&abs, &tdir, LIST_NAME) {
            Ok(r) => {
                temp = Some(tdir);
                r
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&tdir);
                return Err(e);
            }
        }
    } else if abs.is_dir() {
        abs.clone()
    } else {
        return Err("pick a pack folder or a .zip of one".to_string());
    };

    let res = (|| -> Result<ImportPlan, String> {
        let lp = root.join(LIST_NAME);
        let text = fs::read_to_string(&lp)
            .map_err(|e| format!("{LIST_NAME} is missing or not JSON ({e})"))?;
        let data: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{LIST_NAME} is missing or not JSON ({e})"))?;
        let Some(obj) = data.as_object() else {
            return Err(format!("{LIST_NAME} is not an icon pack list of format {FORMAT}"));
        };
        if obj.get("kind").and_then(Value::as_str) != Some(KIND)
            || obj.get("format").and_then(Value::as_i64) != Some(FORMAT)
        {
            return Err(format!("{LIST_NAME} is not an icon pack list of format {FORMAT}"));
        }
        let Some(slots_obj) = obj.get("slots").and_then(Value::as_object) else {
            return Err(format!("{LIST_NAME} is not an icon pack list of format {FORMAT}"));
        };

        let mut keys: Vec<&String> = slots_obj.keys().collect();
        keys.sort();
        let mut rows = Vec::new();

        for sid in keys {
            let e = &slots_obj[sid];
            let slot = cat.get(sid);
            let mut row = PlanRow {
                slot: sid.clone(),
                known: slot.is_some(),
                level: "error".into(),
                messages: Vec::new(),
                tint: None,
                icon: None,
            };
            let Some(eobj) = e.as_object() else {
                row.messages = vec!["the entry has no \"icon\"".into()];
                rows.push(row);
                continue;
            };
            let Some(rel) = eobj.get("icon").and_then(Value::as_str) else {
                row.messages = vec!["the entry has no \"icon\"".into()];
                rows.push(row);
                continue;
            };
            if let Some(t) = eobj.get("tint").and_then(Value::as_bool) {
                row.tint = Some(t);
            }
            let rel_path = Path::new(rel);
            let bad_rel = rel_path.is_absolute()
                || rel.split(['/', '\\']).any(|seg| seg == "..")
                || rel_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::RootDir));
            let full = root.join(rel_path);
            if bad_rel
                || (!full.exists()
                    && !full
                        .parent()
                        .map(|p| inside_root(p, &root))
                        .unwrap_or(false))
                || (full.exists() && !inside_root(&full, &root))
            {
                row.messages = vec!["the icon points outside the pack".into()];
                rows.push(row);
                continue;
            }
            let ic_opt = if full.is_file() {
                Some(picture::locate(&full))
            } else {
                icon_of_source(&full.to_string_lossy())
            };
            let Some(ic) = ic_opt.filter(|i| !i.files().is_empty()) else {
                row.messages = vec![format!("no picture found at {rel}")];
                rows.push(row);
                continue;
            };
            if ic.files().iter().any(|(_, _, p)| !inside_root(p, &root)) {
                row.messages = vec!["a picture of it links outside the pack".into()];
                rows.push(row);
                continue;
            }
            let Some(sl) = slot else {
                row.messages = vec!["no such icon place on this system (skipped)".into()];
                row.level = "warn".into();
                row.icon = Some(ic);
                rows.push(row);
                continue;
            };
            let eff_tint = row.tint.unwrap_or(sl.tint);
            let msgs = picture::check(&ic, &sl.sizes, eff_tint);
            row.level = picture::worst(&msgs).to_string();
            row.messages = msgs
                .into_iter()
                .filter(|(lvl, _)| lvl != "ok")
                .map(|(_, txt)| txt)
                .collect();
            row.icon = Some(ic);
            rows.push(row);
        }

        let pack_name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                abs.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("pack")
                    .to_string()
            });
        let author = obj
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        Ok(ImportPlan {
            path: abs,
            name: pack_name,
            author,
            rows,
            temp: None,
        })
    })();

    match res {
        Ok(mut plan) => {
            plan.temp = temp;
            Ok(plan)
        }
        Err(e) => {
            if let Some(t) = temp {
                let _ = fs::remove_dir_all(t);
            }
            Err(e)
        }
    }
}

pub fn keep_icons(
    plan: &ImportPlan,
    kind: &str,
) -> Result<BTreeMap<String, ChoiceEntry>, String> {
    let stamp = format_timestamp_now();
    let slug = safe_name(&plan.name);
    let short_slug: String = slug.chars().take(40).collect();
    let dest_root = picture::store_dir()
        .join(kind)
        .join(format!("{short_slug}-{stamp}-{}", std::process::id()));
    let mut changes = BTreeMap::new();
    for r in plan.usable() {
        let Some(ic) = &r.icon else {
            continue;
        };
        let sub = dest_root.join(safe_name(&r.slot));
        for (_, _, p) in ic.files() {
            let rel = p.strip_prefix(&ic.folder).unwrap_or(Path::new(p.file_name().unwrap_or_default()));
            let target = sub.join(rel);
            if let Some(tp) = target.parent() {
                fs::create_dir_all(tp).map_err(|e| e.to_string())?;
            }
            fs::copy(&p, &target).map_err(|e| e.to_string())?;
        }
        changes.insert(
            r.slot.clone(),
            ChoiceEntry {
                source: sub.join(&ic.name).to_string_lossy().to_string(),
                tint: r.tint,
            },
        );
    }
    Ok(changes)
}

pub fn apply_import(plan: &mut ImportPlan) -> Result<Value, store::StoreError> {
    gate::check().map_err(store::StoreError::Refused)?;
    let kept = keep_icons(plan, "packs").map_err(store::StoreError::Failed)?;
    let mut changes: BTreeMap<String, Option<ChoiceEntry>> = BTreeMap::new();
    for (k, v) in &kept {
        changes.insert(k.clone(), Some(v.clone()));
    }
    if !changes.is_empty() {
        store::save(
            &changes,
            &format!("Import icon pack {} ({} icons)", plan.name, changes.len()),
        )?;
    }
    let folder = kept
        .values()
        .next()
        .and_then(|e| Path::new(&e.source).parent().and_then(Path::parent))
        .map(|p| p.to_string_lossy().to_string());
    let set_keys: Vec<String> = kept.keys().cloned().collect();
    let pack_name = plan.name.clone();
    plan.close();
    Ok(json!({
        "pack": pack_name,
        "set": set_keys,
        "folder": folder,
    }))
}
