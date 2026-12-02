//! Read-only `--list --json` and `--plan` views matching `nfua_import/listing.py`.

use crate::devices::{self, Device, ProbeState};
use crate::plan::{self, Plan};
use crate::safety;
use crate::scan::{self, ScanError};
use crate::settings::{self, Settings};
use crate::state::{self, State};
use serde_json::{json, Value};

pub fn everything() -> Value {
    let s = settings::load();
    let st = State::load();
    let (devs, err) = match devices::discover() {
        Ok(d) => (d, None),
        Err(e) => (Vec::new(), Some(e.message)),
    };

    let mut out = Vec::with_capacity(devs.len());
    for d in &devs {
        let mut p = d.public_json();
        if let Some(obj) = p.as_object_mut() {
            obj.insert("last_import".into(), json!(st.last_import(&d.id)));
            obj.insert(
                "imported_before".into(),
                json!(st.imported_keys(&d.id).len()),
            );
        }
        out.push(p);
    }

    let mut known_entries: Vec<(&String, &state::DeviceRecord)> = st.devices.iter().collect();
    known_entries.sort_by(|a, b| a.0.cmp(b.0));
    let known: Vec<Value> = known_entries
        .into_iter()
        .map(|(k, v)| {
            json!({
                "id": k,
                "name": v.name,
                "kind": v.kind,
                "last_import": v.last_import,
                "imported": v.imported.len(),
            })
        })
        .collect();

    json!({
        "devices": out,
        "error": err,
        "remembered": known,
        "settings": Value::Object(s.to_map()),
        "destinations": settings::destinations(&s).to_json(),
        "gate": safety::gate(),
        "state_folder": state::state_folder().to_string_lossy(),
    })
}

pub fn pick(spec: Option<&str>) -> Result<Device, String> {
    let devs = match devices::discover() {
        Ok(d) => d,
        Err(e) => {
            if spec.is_none() || spec.unwrap_or("").is_empty() {
                return Err(e.message);
            }
            Vec::new()
        }
    };
    if let Some(sp) = spec.filter(|s| !s.is_empty()) {
        return devices::resolve(sp, Some(&devs))
            .ok_or_else(|| format!("no device {sp:?} (see --list --json)"));
    }
    if devs.len() == 1 {
        return Ok(devs[0].clone());
    }
    if devs.is_empty() {
        return Err("no phone, camera or memory card with photos is connected".into());
    }
    let ids: Vec<&str> = devs.iter().map(|d| d.id.as_str()).collect();
    Err(format!(
        "several devices are connected: name one with --device ({})",
        ids.join(", ")
    ))
}

pub enum MakePlanErr {
    Locked,
    Message(String),
}

pub fn make_plan(dev: &mut Device, all_items: bool, s: Option<&Settings>) -> Result<Plan, MakePlanErr> {
    match devices::probe(dev) {
        ProbeState::Ready => {}
        ProbeState::Locked => return Err(MakePlanErr::Locked),
        ProbeState::Error(msg) => return Err(MakePlanErr::Message(msg)),
    }
    let files = match scan::scan(dev, None::<fn(usize, &str) -> bool>) {
        Ok(f) => f,
        Err(ScanError::Cancelled) => return Err(MakePlanErr::Message("cancelled".into())),
        Err(ScanError::Gio(e)) => {
            if e.is_locked() && dev.kind == "iphone" {
                dev.locked = true;
                return Err(MakePlanErr::Locked);
            }
            return Err(MakePlanErr::Message(e.message));
        }
    };
    let loaded;
    let sett = match s {
        Some(v) => v,
        None => {
            loaded = settings::load();
            &loaded
        }
    };
    let st = State::load();
    Ok(plan::build(dev.clone(), &files, sett, &st, all_items))
}

pub fn plan_json(spec: Option<&str>, all_items: bool) -> Value {
    let mut dev = match pick(spec) {
        Ok(d) => d,
        Err(why) => return json!({"done": false, "why": why}),
    };
    let s = settings::load();
    match make_plan(&mut dev, all_items, Some(&s)) {
        Ok(p) => {
            let mut out = plan::summary_json(&p, &s);
            if let Some(obj) = out.as_object_mut() {
                obj.insert("done".into(), json!(true));
                obj.insert("gate".into(), json!(safety::gate()));
            }
            out
        }
        Err(MakePlanErr::Locked) => json!({
            "done": false,
            "why": devices::LOCKED_TEXT,
            "locked": true,
            "device": dev.public_json(),
        }),
        Err(MakePlanErr::Message(why)) => json!({
            "done": false,
            "why": why,
            "device": dev.public_json(),
        }),
    }
}
