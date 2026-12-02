//! Checked settings write path (`--set`, command socket) mirroring `nfua_backup.apply`.

use serde_json::{Map, Value};

use crate::repo::{self, ResticRepo};
use crate::runner;
use crate::safety;
use crate::schedule;
use crate::settings::{self, SCHEDULE_KEYS};

pub fn write_many(raw_vals: &Map<String, Value>) -> Result<(), String> {
    let mut vals = raw_vals.clone();
    let needs_gate = vals
        .keys()
        .any(|k| SCHEDULE_KEYS.contains(&k.as_str()) || k == "target" || k == "kind");
    if needs_gate {
        safety::require()?;
    }

    if let Some(tval) = vals.remove("target") {
        let tstr = tval
            .as_str()
            .ok_or_else(|| "target must be text".to_string())?;
        runner::set_target(tstr)?;
    }

    if vals.get("kind").and_then(Value::as_str) == Some("encrypted") {
        if repo::restic_bin().is_none() {
            return Err(repo::MISSING_RESTIC.to_string());
        }
        let s = settings::load();
        let target = runner::where_target(&s)
            .map_err(|why| format!("choose where to save backups first ({why})"))?;
        let mut rr = ResticRepo::new(s, target);
        if let Err(e) = rr.password() {
            if e.is_need_password() {
                return Err(
                    "set the password of the encrypted backup first (nfua-backup --set-password)"
                        .to_string(),
                );
            }
            return Err(e.message().to_string());
        }
    }

    let has_sched = vals
        .keys()
        .any(|k| SCHEDULE_KEYS.contains(&k.as_str()));

    if !vals.is_empty() {
        settings::save(&vals)?;
    }

    if has_sched {
        if let Some(err) = schedule::sync(&settings::load())? {
            return Err(format!("saved, but the timer: {err}"));
        }
    }
    Ok(())
}
