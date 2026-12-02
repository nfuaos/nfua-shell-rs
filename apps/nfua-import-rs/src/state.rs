//! Persistent import state (`~/.local/state/nfua/import/{devices,hashes}.json`).

use crate::safety;
use crate::settings::CFG_APP;
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn state_folder() -> PathBuf {
    paths::app_dir(XdgKind::State, CFG_APP)
        .unwrap_or_else(|_| paths::home_dir().join(".local/state/nfua").join(CFG_APP))
}

pub fn item_key(rel: &str, size: u64) -> String {
    format!("{rel}\t{size}")
}

#[derive(Debug, Clone, Default)]
pub struct DeviceRecord {
    pub name: String,
    pub kind: String,
    pub last_import: Option<f64>,
    pub imported: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct HashRecord {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct State {
    pub devices: HashMap<String, DeviceRecord>,
    pub hashes: HashMap<String, HashRecord>,
    pub dirty: bool,
}

impl State {
    pub fn load() -> Self {
        let folder = state_folder();
        let dev_map = config::read(&folder.join("devices.json"));
        let hash_map = config::read(&folder.join("hashes.json"));

        let mut devices = HashMap::new();
        for (id, val) in dev_map {
            if let Some(obj) = val.as_object() {
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let kind = obj
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let last_import = obj.get("last_import").and_then(Value::as_f64);
                let imported = obj
                    .get("imported")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                devices.insert(
                    id,
                    DeviceRecord {
                        name,
                        kind,
                        last_import,
                        imported,
                    },
                );
            }
        }

        let mut hashes = HashMap::new();
        for (digest, val) in hash_map {
            if let Some(obj) = val.as_object() {
                if let (Some(p), Some(sz)) = (
                    obj.get("path").and_then(Value::as_str),
                    obj.get("size").and_then(Value::as_u64),
                ) {
                    hashes.insert(
                        digest,
                        HashRecord {
                            path: p.to_string(),
                            size: sz,
                        },
                    );
                }
            }
        }

        Self {
            devices,
            hashes,
            dirty: false,
        }
    }

    pub fn imported_keys(&self, dev_id: &str) -> HashSet<String> {
        self.devices
            .get(dev_id)
            .map(|r| r.imported.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn last_import(&self, dev_id: &str) -> Option<f64> {
        self.devices.get(dev_id).and_then(|r| r.last_import)
    }

    pub fn mark(&mut self, dev_id: &str, dev_name: &str, dev_kind: &str, rel: &str, size: u64) {
        let entry = self.devices.entry(dev_id.to_string()).or_default();
        entry.name = dev_name.to_string();
        entry.kind = dev_kind.to_string();
        let k = item_key(rel, size);
        if !entry.imported.iter().any(|x| x == &k) {
            entry.imported.push(k);
        }
        self.dirty = true;
    }

    pub fn finish(&mut self, dev_id: &str, dev_name: &str, dev_kind: &str) {
        let entry = self.devices.entry(dev_id.to_string()).or_default();
        entry.name = dev_name.to_string();
        entry.kind = dev_kind.to_string();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        entry.last_import = Some(now);
        self.dirty = true;
    }

    pub fn known(&self, digest: &str, skip: &HashSet<PathBuf>) -> Option<PathBuf> {
        let rec = self.hashes.get(digest)?;
        if rec.path.is_empty() {
            return None;
        }
        let rp = safety::resolve_realpath(Path::new(&rec.path));
        if skip.contains(&rp) {
            return None;
        }
        if let Ok(meta) = fs::metadata(&rp) {
            if meta.is_file() && meta.len() == rec.size {
                return Some(rp);
            }
        }
        None
    }

    pub fn add_hash(&mut self, digest: &str, path: &Path, size: u64) {
        let rp = safety::resolve_realpath(path);
        self.hashes.insert(
            digest.to_string(),
            HashRecord {
                path: rp.to_string_lossy().into_owned(),
                size,
            },
        );
        self.dirty = true;
    }

    pub fn forget(&mut self, dev_id: &str) {
        if self.devices.remove(dev_id).is_some() {
            self.dirty = true;
        }
    }

    pub fn save(&mut self) -> Result<(), String> {
        if !self.dirty {
            return Ok(());
        }
        let folder = state_folder();
        let dev_path = folder.join("devices.json");
        let hash_path = folder.join("hashes.json");
        safety::check_write(&dev_path)?;
        safety::check_write(&hash_path)?;

        fs::create_dir_all(&folder).map_err(|e| e.to_string())?;

        let mut dev_map = Map::new();
        for (id, rec) in &self.devices {
            let mut obj = Map::new();
            obj.insert("name".into(), json!(rec.name));
            obj.insert("kind".into(), json!(rec.kind));
            if let Some(ts) = rec.last_import {
                obj.insert("last_import".into(), json!(ts));
            }
            obj.insert("imported".into(), json!(rec.imported));
            dev_map.insert(id.clone(), Value::Object(obj));
        }

        let mut hash_map = Map::new();
        for (digest, rec) in &self.hashes {
            hash_map.insert(
                digest.clone(),
                json!({
                    "path": rec.path,
                    "size": rec.size,
                }),
            );
        }

        atomic_write_json(&dev_path, &dev_map)?;
        atomic_write_json(&hash_path, &hash_map)?;
        self.dirty = false;
        Ok(())
    }
}

fn atomic_write_json(path: &Path, data: &Map<String, Value>) -> Result<(), String> {
    use std::io::Write;
    let body = serde_json::to_string(data).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())?;
    let _ = f.sync_all();
    drop(f);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}
