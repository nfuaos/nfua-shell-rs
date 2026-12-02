//! `--list --json`, `--plan backup`, and `--plan restore` mirroring `nfua_backup.listing`.

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::conditions;
use crate::drives;
use crate::engine;
use crate::fmt_util::{fmt_iso_minutes, fmt_iso_seconds};
use crate::repo::{self, Repo, VersionRow};
use crate::restore;
use crate::runner;
use crate::safety;
use crate::schedule;
use crate::settings::{self, APP, VERSION};

pub fn snapshot_row(v: &VersionRow, sizes: bool) -> Value {
    let mut row = Map::new();
    row.insert("name".into(), json!(v.name));
    row.insert("id".into(), json!(v.id));
    row.insert(
        "time".into(),
        match v.time {
            Some(t) => json!(fmt_iso_seconds(t)),
            None => Value::Null,
        },
    );
    row.insert("status".into(), json!(v.status));
    row.insert("files".into(), json!(v.files));
    row.insert("bytes".into(), json!(v.bytes));
    row.insert("bytes_new".into(), json!(v.bytes_new));
    row.insert("mode".into(), json!(v.mode));
    row.insert("warnings".into(), json!(v.warnings));
    if let Some(ref p) = v.path {
        let mut parts: Vec<&str> = Vec::new();
        if p.join("home").is_dir() {
            parts.push("home");
        }
        if p.join("root").is_dir() {
            parts.push("root");
        }
        row.insert("parts".into(), json!(parts));
        if sizes {
            let (own, all) = engine::snapshot_size(p);
            row.insert("own_bytes".into(), json!(own));
            row.insert("all_bytes".into(), json!(all));
        }
    }
    Value::Object(row)
}

pub fn default_items(rp: &mut Repo, v: &VersionRow) -> Vec<String> {
    let mut out = Vec::new();
    for p in ["home", "root"] {
        if rp.exists(v, p).unwrap_or(false) {
            out.push(p.to_string());
        }
    }
    out
}

pub fn snapshot_list(sizes: bool) -> (Option<String>, Option<String>, Vec<Value>, bool) {
    let s = settings::load();
    let target = match runner::where_target(&s) {
        Ok(t) => t,
        Err(why) => return (None, Some(why), Vec::new(), false),
    };
    let mut rp = Repo::open(s, target);
    let where_str = rp.location_dir().to_string_lossy().to_string();
    match rp.versions() {
        Ok(vs) => {
            let rows = vs.iter().map(|v| snapshot_row(v, sizes)).collect();
            (Some(where_str), None, rows, false)
        }
        Err(e) => (
            Some(where_str),
            Some(e.message().to_string()),
            Vec::new(),
            e.is_need_password(),
        ),
    }
}

pub fn everything(sizes: bool) -> Value {
    let s = settings::load();
    let (sdir, why, snaps, need_pw) = snapshot_list(sizes);
    let st = runner::read_state();
    let nxt = schedule::next_run(&s, None);
    let target = runner::where_target(&s).ok();
    let free = target.as_deref().and_then(drives::free_bytes);
    let srcs: Vec<Value> = settings::sources(&s, None)
        .into_iter()
        .map(|x| json!({"kind": x.kind, "path": x.path}))
        .collect();
    let running = if runner::running_pid().is_some() {
        st.get("running").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({
        "app": APP,
        "version": VERSION,
        "settings": s.to_map(),
        "drive": runner::remembered(),
        "kind": s.kind,
        "password_needed": need_pw,
        "target_now": target.as_ref().map(|p| p.to_string_lossy().to_string()),
        "target_missing": why,
        "backup_folder": sdir,
        "free_bytes": free,
        "sources": srcs,
        "excludes": settings::excludes(&s),
        "versions": snaps,
        "schedule": {
            "setting": s.schedule,
            "text": schedule::describe(&s),
            "timer_installed": schedule::installed(),
            "next": nxt.map(fmt_iso_minutes),
        },
        "running": running,
        "last": st.get("last").cloned().unwrap_or(Value::Null),
        "last_ok": st.get("last_ok").cloned().unwrap_or(Value::Null),
        "waits": conditions::reasons(),
        "tools": {
            "rsync": engine::rsync_version(),
            "restic": repo::restic_version(),
        },
        "gate": safety::gate(),
    })
}

pub fn plan_backup() -> Value {
    let s = settings::load();
    let target = match runner::where_target(&s) {
        Ok(t) => t,
        Err(why) => return json!({"would_run": false, "why": why}),
    };
    let mut rp = Repo::open(s, target.clone());
    let kind = rp.kind().to_string();
    if let Repo::Encrypted(ref mut rr) = rp {
        if repo::restic_bin().is_none() {
            return json!({"would_run": false, "why": repo::MISSING_RESTIC, "kind": kind});
        }
        if let Err(e) = rr.password() {
            if e.is_need_password() {
                return json!({
                    "would_run": false,
                    "why": e.message(),
                    "password_needed": true,
                    "kind": kind,
                });
            }
            return json!({"would_run": false, "why": e.message(), "kind": kind});
        }
    }
    let mut est = rp.plan();
    let gone = match rp.prune_plan() {
        Ok(g) => g,
        Err(e) => {
            if e.is_need_password() {
                return json!({
                    "would_run": false,
                    "why": e.message(),
                    "password_needed": true,
                    "kind": kind,
                });
            }
            return json!({"would_run": false, "why": e.message(), "kind": kind});
        }
    };
    let free = drives::free_bytes(&target);
    let need = rp.need_room(&est);
    let has_err = est.get("error").is_some();
    est.insert("would_run".into(), json!(!has_err));
    est.insert("kind".into(), json!(kind));
    est.insert("target".into(), json!(target.to_string_lossy()));
    est.insert(
        "backup_folder".into(),
        json!(rp.location_dir().to_string_lossy()),
    );
    est.insert("free_bytes".into(), json!(free));
    est.insert(
        "enough_room".into(),
        json!(free.map(|f| f >= need).unwrap_or(true)),
    );
    est.insert("links".into(), json!(rp.links()));
    est.insert("would_remove".into(), json!(gone));
    est.insert("waits".into(), json!(conditions::reasons()));
    est.insert("gate".into(), json!(safety::gate()));
    Value::Object(est)
}

pub fn plan_restore(name: &str, items_in: &[String], to: Option<&str>, conflict: &str) -> Value {
    let s = settings::load();
    let target = match runner::where_target(&s) {
        Ok(t) => t,
        Err(why) => return json!({"why": why}),
    };
    let mut rp = Repo::open(s, target);
    let v = match rp.find(name) {
        Ok(Some(v)) => v,
        Ok(None) => return json!({"why": format!("no version {name:?}")}),
        Err(e) => {
            if e.is_need_password() {
                return json!({"why": e.message(), "password_needed": true});
            }
            return json!({"why": e.message()});
        }
    };
    let items = if items_in.is_empty() {
        default_items(&mut rp, &v)
    } else {
        items_in.to_vec()
    };
    let opened = match rp.opened(&v, &items) {
        Ok(o) => o,
        Err(e) => {
            if e.is_need_password() {
                return json!({"why": e.message(), "password_needed": true});
            }
            return json!({"why": e.message()});
        }
    };
    let mut r = match restore::run(
        &opened.view_path,
        &items,
        to.map(Path::new),
        conflict,
        None,
        true,
        None,
        None,
    ) {
        Ok(m) => m,
        Err(e) => return json!({"why": e}),
    };
    r.insert("version".into(), json!(v.name));
    r.insert("items".into(), json!(items));
    r.insert("to".into(), json!(to.unwrap_or("original place")));
    r.insert("conflict".into(), json!(conflict));
    r.insert("gate".into(), json!(safety::gate()));
    Value::Object(r)
}
