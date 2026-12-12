//! `io.github.nfuaos.Restore1`: restore points, on the user's click only.
//!
//! The list of points is not part of the interface: clients read the index below
//! `/var/lib/nfua-restore/points`. A restore is scheduled here and carried out by the boot step of the
//! restore package at the next start.
//!
//! The one job slot is taken only after polkit said yes: a caller who leaves the password prompt open
//! holds nothing.

use super::{args, method, not_supported, Access, Bus, Event, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Kind, Result};
use crate::points::{self, Disk, JobLock, Points};
use crate::polkit::Caller;
use crate::runner::Runner;
use crate::Config;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use zbus::message::Body;

const CREATE: &str = "io.github.nfuaos.restore.create";
const DELETE: &str = "io.github.nfuaos.restore.delete";
const PIN: &str = "io.github.nfuaos.restore.pin";
const CONFIGURE: &str = "io.github.nfuaos.restore.configure";
const RESTORE: &str = "io.github.nfuaos.restore.restore";
const BOOT_ONCE: &str = "io.github.nfuaos.restore.bootonce";

const SERVICE_VERSION: &str = "1.1";
/// What this helper can do beyond 1.0; clients feature-detect, never compare versions.
const FEATURES: &[&str] = &["btrfs-v2", "instant-restore", "boot-once", "boot-entries", "apt-tx", "keep-identity"];

type Sig = &'static [(&'static str, &'static str)];
const REQUEST: Sig = &[("request", "s")];
const RESULT: Sig = &[("result", "s")];
const TOKEN: Sig = &[("token", "s")];

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("Create", REQUEST, RESULT),
    method("Delete", REQUEST, RESULT),
    method("Pin", REQUEST, RESULT),
    method("Restore", REQUEST, RESULT),
    method("Describe", REQUEST, RESULT),
    method("BootOnce", REQUEST, RESULT),
    method("Configure", REQUEST, RESULT),
    method("CancelRestore", TOKEN, &[("cancelled", "b")]),
    method("Cancel", TOKEN, &[("stopping", "b")]),
];

pub static INFO: Info = Info {
    key: "restore",
    iface: "io.github.nfuaos.Restore1",
    path: "/io/github/nfuaos/Restore1",
    state_dir: points::STATE,
    methods: METHODS,
    signals: &[("Progress", &[("token", "s"), ("phase", "s"), ("percent", "d"), ("text", "s")])],
    properties: &[],
};

/// Methods that need the job slot.
const JOBS: &[&str] = &["Create", "Delete", "Restore", "BootOnce"];
const MAX_REQUEST: usize = 64 * 1024;
/// How long a short change waits for a job of the timer or the package manager.
const SHORT_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct Job {
    token: String,
    uid: u32,
    op: String,
    cancelled: bool,
    phase: String,
    percent: f64,
}

#[derive(Default)]
struct Jobs {
    running: Option<Job>,
    /// Polkit is still being asked about these.
    waiting: Vec<Job>,
}

pub struct Restore {
    cfg: Config,
    runner: Arc<dyn Runner>,
    disk: Disk,
    jobs: Mutex<Jobs>,
    bus: Mutex<Option<Arc<dyn Bus>>>,
    /// `Describe` is open to everybody and may run `lsinitramfs`: rate-limited.
    describe_limit: super::RateLimit,
}

/// Open `Describe` calls: at most this many in `DESCRIBE_WINDOW`.
const DESCRIBE_MAX: usize = 8;
const DESCRIBE_WINDOW: Duration = Duration::from_secs(10);

/// Gives the job slot back, whatever happens.
struct Slot<'a>(&'a Restore, String);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.jobs().running = None;
    }
}

impl Slot<'_> {
    fn emit(&self, phase: &str, percent: f64, text: &str) {
        self.0.emit(&self.1, phase, percent, text);
    }
}

impl Restore {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        let disk = points::real_disk(&cfg);
        Self { cfg, runner, disk, jobs: Mutex::default(), bus: Mutex::default(), describe_limit: super::RateLimit::new(DESCRIBE_MAX, DESCRIBE_WINDOW) }
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn points(&self) -> Points {
        Points::new(&self.cfg, self.runner.clone(), self.disk.clone())
    }

    fn emit(&self, token: &str, phase: &str, percent: f64, text: &str) {
        if let Some(j) = self.jobs().running.as_mut().filter(|j| j.token == token) {
            j.phase = phase.into();
            j.percent = percent;
        }
        let bus = self.bus.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(bus) = bus {
            bus.emit(&INFO, Event::Progress { token, phase, percent, text });
        }
    }

    /// Permission was given: take the slot, unless the caller cancelled or someone was faster.
    fn claim(&self, token: &str, uid: u32, op: &str) -> Result<Slot<'_>> {
        let mut jobs = self.jobs();
        let at = jobs.waiting.iter().position(|j| j.token == token && j.uid == uid && j.op == op);
        let Some(mut job) = at.map(|i| jobs.waiting.remove(i)) else {
            return Err(HelperError::failed("this request is not known any more"));
        };
        if job.cancelled {
            return Err(HelperError::new(Kind::Cancelled, "cancelled before it started; nothing was made"));
        }
        if jobs.running.is_some() {
            return points::busy();
        }
        job.phase = "prepare".into();
        jobs.running = Some(job);
        Ok(Slot(self, token.to_string()))
    }

    /// Only a running or waiting Create, and only the caller's own.
    fn cancel(&self, token: &str, uid: u32) -> bool {
        let mut jobs = self.jobs();
        let Jobs { running, waiting } = &mut *jobs;
        let mine = |j: &&mut Job| j.token == token && j.op == "Create" && (j.uid == uid || uid == 0);
        match running.iter_mut().chain(waiting.iter_mut()).find(mine) {
            Some(j) => {
                j.cancelled = true;
                true
            }
            None => false,
        }
    }

    fn info_json(&self) -> Value {
        let p = self.points();
        let job = self.jobs().running.clone();
        let esp_env = crate::bootmenu::esp_env_path(&self.cfg).is_some();
        let failed = points::read_json(&self.cfg.path(&format!("{}/failed.json", crate::trial::RUN_DIR)));
        json!({
            "version": SERVICE_VERSION,
            "engine": p.kind.name(),
            "engine_why": p.why,
            "methods": ["Create", "Delete", "Pin", "Restore", "Describe", "BootOnce", "Configure", "CancelRestore", "Cancel"],
            "busy": job.is_some(),
            "job": job.map(|j| json!({"op": j.op, "phase": j.phase, "percent": j.percent})),
            "pending": p.pending(),
            "layout": p.layout.name(),
            "trial": p.trial.as_ref().map(|t| json!({"id": t.id, "mode": t.mode})),
            "trial_failed": failed,
            "boot": {
                "grub": self.cfg.path("/boot/grub/grub.cfg").is_file(),
                "esp_env": esp_env,
                "tries": crate::bootmenu::esp_env(&self.cfg).map(|e| nfua_btrfs::bootcount::tries(&e)),
                "previous_working": p.previous_working().and_then(|m| m["id"].as_str().map(str::to_string)),
                "trial_entries": p.kind == points::Kind::Btrfs && !p.separate_boot(),
                "trial_why_not": (p.kind == points::Kind::Btrfs && p.separate_boot()).then_some(crate::bootmenu::SEPARATE_BOOT),
            },
            "features": FEATURES,
        })
    }

    fn create(&self, c: &Caller, token: &str, text: &str, kind: &str, pinned: bool) -> Result<Value> {
        let slot = self.claim(token, c.uid, "Create")?;
        let p = self.points();
        if !p.enabled() {
            return Err(HelperError::new(
                Kind::ProtectionOff,
                "system protection is off: turn it on in Configure first",
            ));
        }
        let _lock = JobLock::take(&self.cfg, Duration::ZERO)?;
        slot.emit("prepare", 0.0, "Getting ready");
        let stop = || self.jobs().running.as_ref().is_some_and(|j| j.cancelled);
        let meta = p.create(text, kind, pinned, &|ph, pc, t| slot.emit(ph, pc, t), &stop)?;
        self.menu(&p);
        slot.emit("done", 100.0, meta["id"].as_str().unwrap_or(""));
        Ok(meta)
    }

    fn delete(&self, c: &Caller, token: &str, ids: &[String], elevated: bool) -> Result<Value> {
        let _slot = self.claim(token, c.uid, "Delete")?;
        let p = self.points();
        let _lock = JobLock::take(&self.cfg, Duration::ZERO)?;
        if !elevated {
            let pending_id = p.pending().and_then(|x| x["id"].as_str().map(str::to_string));
            for id in ids {
                if pending_id.as_deref() == Some(id.as_str()) {
                    return Err(HelperError::new(
                        Kind::Refused,
                        format!("restore point {id} is scheduled for restore: administrator authorization is required"),
                    ));
                }
                if p.get(id).is_some_and(|m| m["pinned"] == true) {
                    return Err(HelperError::new(
                        Kind::Refused,
                        format!("restore point {id} is pinned: administrator authorization is required"),
                    ));
                }
            }
        }
        let (mut gone, mut missing) = (Vec::new(), Vec::new());
        for id in ids {
            if p.get(id).is_none() && !p.exists(id)? {
                missing.push(id);
                continue;
            }
            if p.pending().is_some_and(|x| x["id"] == id.as_str()) {
                p.cancel_pending()?;
            }
            p.delete(id)?;
            gone.push(id);
        }
        if !gone.is_empty() {
            p.measure();
            // A deleted snapshot never stays in the boot menu.
            self.menu(&p);
        }
        Ok(json!({"deleted": gone, "missing": missing}))
    }

    fn restore(&self, c: &Caller, token: &str, id: &str, now: bool, keep_identity: Option<bool>) -> Result<Value> {
        let slot = self.claim(token, c.uid, "Restore")?;
        let mut p = self.points();
        if let Some(k) = keep_identity {
            p.settings.insert("keep_identity".into(), k.into());
        }
        let _lock = JobLock::take(&self.cfg, Duration::ZERO)?;
        if !now {
            return Ok(json!({"pending": p.schedule(id, c.uid, keep_identity)?, "restart_needed": true}));
        }
        // apt's and dpkg's own locks stay held for the whole swap: no package run can start in between.
        let _package_locks = self.instant_ok(&p)?;
        slot.emit("restore", 0.0, "Restoring the system");
        let log = |t: &str| slot.emit("restore", 50.0, t);
        let out = p.restore(id, None, &|ph, pc, t| slot.emit(ph, pc, t), &log)?;
        let mut res = out.result;
        res["finished"] = crate::store::unix_now_f64().into();
        res["by_uid"] = c.uid.into();
        res["requested"] = res["finished"].clone();
        if let Some(next) = &out.next_state_dir {
            points::write_json(&next.join("last-result.json"), &res, 0o644)?;
        }
        if res["ok"] != true {
            return Err(HelperError::failed(res["message"].as_str().unwrap_or("the restore did not finish").to_string()));
        }
        // The menu file of the running (old) root is the undo point's now: the restored system writes
        // its own at its first start (nfua-snapshot-sync), never into the undo point.
        slot.emit("done", 100.0, id);
        let undo = res["undo_id"].as_str().map(str::to_string);
        Ok(json!({
            "done": true, "result": res, "undo_id": undo,
            "undo_label": undo.as_ref().map(|u| format!("@broken-{u}")), "restart_needed": true,
        }))
    }

    /// Rewrite the boot menu's snapshot entries after a change (best-effort: the next package run or
    /// start rewrites them too).
    fn menu(&self, p: &Points) {
        if let Err(e) = crate::bootmenu::refresh(p, &self.runner) {
            eprintln!("nfua-helperd: the boot menu snapshot entries were not refreshed: {}", e.message);
        }
    }

    /// `when: "now"` only where it is safe at once: a btrfs system with `/boot` inside the root, no
    /// package manager at work (its locks are taken and returned, so none can start), and no container
    /// data in nested subvolumes that is in use. Anything that cannot be told refuses (the restore then
    /// runs at the next start, before the desktop).
    fn instant_ok(&self, p: &Points) -> Result<crate::store::PackageLocks> {
        let refuse = |why: &str| HelperError::new(Kind::Refused, format!("{why}; restore at the next start instead"));
        if p.kind != points::Kind::Btrfs {
            return Err(refuse("an instant restore needs a btrfs system"));
        }
        if p.separate_boot() {
            return Err(refuse("/boot is a separate partition, which a running system cannot swap safely"));
        }
        let locks = crate::store::PackageLocks::take(&self.cfg).map_err(|why| refuse(&why))?;
        let nested = p
            .nested(&self.cfg.path("/").to_string_lossy())
            .ok_or_else(|| refuse("the nested subvolumes could not be listed"))?;
        if !nested.is_empty() && p.trial.is_none() {
            return Err(refuse(&format!("nested subvolumes are in use ({})", nested.join(", "))));
        }
        Ok(locks)
    }

    /// The record of one snapshot for the window: what it holds, whether the boot menu can start it,
    /// and what changed since.
    /// Read-only: nothing is written (the initrd answers are not saved; only the authorized paths
    /// that rewrite the menu keep them).
    fn describe(&self, id: &str) -> Result<Value> {
        self.describe_limit.check("Describe")?;
        let p = self.points();
        let Some(meta) = p.info(id).or_else(|| p.get(id)) else {
            return Err(HelperError::new(Kind::NotFound, format!("there is no restore point {id}")));
        };
        let tree = p.tree(id)?;
        let bootable = match crate::bootmenu::menu_input_with(&p, &self.runner, crate::bootmenu::Cache::ReadOnly) {
            Ok(m) if m.all.iter().any(|s| s.id == id) => json!({"grub": true, "why_not": null}),
            Ok(m) if m.unsupported.is_some() => json!({"grub": false, "why_not": m.unsupported, "supported": false}),
            Ok(_) if p.kind != points::Kind::Btrfs => json!({"grub": false, "why_not": "only btrfs snapshots can be started"}),
            Ok(_) => json!({"grub": false, "why_not": "no kernel of this snapshot can start it as a trial"}),
            Err(e) => json!({"grub": false, "why_not": e.message}),
        };
        let diff = match meta["apt"]["changed"].clone() {
            Value::Null => crate::snapshot_modes::diff(&points::packages(&tree), &points::packages(&self.cfg.path("/"))),
            d => d,
        };
        let mut info = meta.clone();
        if let Some(o) = info.as_object_mut() {
            o.remove("planned");
        }
        Ok(json!({"info": info, "bootable": bootable, "diff": diff}))
    }

    /// Start a snapshot once at the next start (`id`), or go back to the current system (`"current"`).
    fn boot_once(&self, c: &Caller, token: &str, id: &str) -> Result<Value> {
        let _slot = self.claim(token, c.uid, "BootOnce")?;
        let _lock = JobLock::take(&self.cfg, Duration::ZERO)?;
        if crate::bootmenu::esp_env_path(&self.cfg).is_none() {
            return Err(HelperError::new(Kind::NotSupported, "this computer starts without an EFI system partition; use the boot menu instead"));
        }
        if id == "current" {
            crate::bootmenu::esp_reset(&self.cfg)?;
            return Ok(json!({"loader": "grub", "entry": null, "restart_needed": true}));
        }
        let p = self.points();
        let menu = crate::bootmenu::menu_input(&p, &self.runner)?;
        if let Some(why) = &menu.unsupported {
            return Err(HelperError::new(Kind::NotSupported, why.clone()));
        }
        if !menu.all.iter().any(|s| s.id == id) {
            return Err(HelperError::new(Kind::Refused, format!("snapshot {id} cannot be started from the boot menu")));
        }
        // The entry must be in the menu file the next start reads.
        crate::bootmenu::refresh(&p, &self.runner)?;
        let entry = format!("nfua-snap-{id}");
        crate::bootmenu::esp_boot_once(&self.cfg, &entry)?;
        Ok(json!({"loader": "grub", "entry": entry, "restart_needed": true}))
    }

    fn configure(&self, settings: &serde_json::Map<String, Value>) -> Result<Value> {
        let _lock = JobLock::take(&self.cfg, SHORT_WAIT)?;
        let conf_path = self.cfg.path(points::CONF);
        let prev_conf = std::fs::read(&conf_path).ok();
        let now = points::save_settings(&self.cfg, settings)?;
        let timer = if settings.contains_key("schedule") || settings.contains_key("enabled") {
            match self.points().apply_schedule(&now) {
                Ok(t) => t,
                Err(e) => {
                    match &prev_conf {
                        Some(old) => {
                            let _ = crate::store::write_atomic(&conf_path, old, 0o644);
                        }
                        None => {
                            let _ = std::fs::remove_file(&conf_path);
                        }
                    }
                    return Err(e);
                }
            }
        } else {
            Value::Null
        };
        self.menu(&self.points());
        Ok(json!({"settings": now, "timer": timer}))
    }
}

/// The JSON object of a job request, and its token.
fn request(body: &Body) -> Result<(Value, String)> {
    let (text,): (String,) = args(body)?;
    if text.len() > MAX_REQUEST {
        return Err(HelperError::invalid("the request is too large"));
    }
    let v: Value = serde_json::from_str(&text)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| HelperError::invalid("request must be a JSON object"))?;
    let token = check_token(v["token"].as_str().unwrap_or(""))?;
    Ok((v, token))
}

fn check_token(t: &str) -> Result<String> {
    if points::is_token(t) { Ok(t.into()) } else { Err(HelperError::invalid("token missing or not valid")) }
}

fn flag(v: &Value) -> Result<bool> {
    match v {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(HelperError::invalid("pinned must be true or false")),
    }
}

fn text(v: Value) -> Reply {
    Reply::Text(v.to_string())
}

impl Service for Restore {
    fn info(&self) -> &'static Info {
        &INFO
    }

    /// A second job answers `Busy` at once, and `Cancel` must get through while one runs.
    fn locks_itself(&self) -> bool {
        true
    }

    fn connect(&self, bus: Arc<dyn Bus>) {
        *self.bus.lock().unwrap_or_else(PoisonError::into_inner) = Some(bus);
    }

    fn asking(&self, method: &str, request: &Value, caller: &Caller, open: bool) {
        let Some(token) = request["token"].as_str().filter(|_| JOBS.contains(&method)) else { return };
        if open {
            self.jobs().waiting.push(Job {
                token: token.into(),
                uid: caller.uid,
                op: method.into(),
                cancelled: false,
                phase: "authorize".into(),
                percent: 0.0,
            });
            self.emit(token, "authorize", 0.0, "Waiting for permission");
        } else {
            let mut jobs = self.jobs();
            let at = jobs.waiting.iter().position(|j| j.token == token && j.uid == caller.uid && j.op == method);
            at.map(|i| jobs.waiting.remove(i));
        }
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        // No password for nothing.
        if JOBS.contains(&method) && self.jobs().running.is_some() {
            return points::busy();
        }
        Ok(match method {
            "GetInfo" => Prepared::new(Access::Probe(None), json!({}), move |_| Ok(text(self.info_json()))),
            "Create" => {
                let (v, token) = request(body)?;
                let kind = match &v["type"] {
                    Value::Null => "Manual",
                    t => points::TYPES
                        .iter()
                        .find(|k| t == **k && **k != "Undo")
                        .ok_or_else(|| HelperError::invalid("unknown restore point type"))?,
                };
                let about = points::clean_description(&v["description"])?;
                let pinned = flag(&v["pinned"])?;
                let log = json!({"token": token, "type": kind, "description": about, "pinned": pinned});
                Prepared::new(Access::Change(CREATE), log, move |c| {
                    self.create(c, &token, &about, kind, pinned).map(text)
                })
            }
            "Delete" => {
                let (v, token) = request(body)?;
                let list = v["ids"].as_array().filter(|l| (1..=500).contains(&l.len()));
                let mut ids = list
                    .ok_or_else(|| HelperError::invalid("ids must be a list of restore point ids"))?
                    .iter()
                    .map(points::check_id)
                    .collect::<Result<Vec<_>>>()?;
                ids.sort();
                ids.dedup();
                let p = self.points();
                let pending_id = p.pending().and_then(|x| x["id"].as_str().map(str::to_string));
                let elevated = ids.iter().any(|id| {
                    pending_id.as_deref() == Some(id.as_str())
                        || p.get(id).is_some_and(|m| m["pinned"] == true)
                });
                let action = if elevated { RESTORE } else { DELETE };
                Prepared::new(Access::Change(action), json!({"token": token, "ids": ids}), move |c| {
                    self.delete(c, &token, &ids, elevated).map(text)
                })
            }
            "Pin" => {
                let (v, _) = request(body)?;
                let (id, pinned) = (points::check_id(&v["id"])?, flag(&v["pinned"])?);
                Prepared::new(Access::Change(PIN), json!({"id": id, "pinned": pinned}), move |_| {
                    let _lock = JobLock::take(&self.cfg, SHORT_WAIT)?;
                    self.points().set_pinned(&id, pinned).map(text)
                })
            }
            "Restore" => {
                let (v, token) = request(body)?;
                let id = points::check_id(&v["id"])?;
                let now = match v["when"].as_str() {
                    None if v["when"].is_null() => false,
                    Some("next_start") => false,
                    Some("now") => true,
                    _ => return Err(HelperError::invalid("when must be now or next_start")),
                };
                let keep = match &v["keep_identity"] {
                    Value::Null => None,
                    Value::Bool(b) => Some(*b),
                    _ => return Err(HelperError::invalid("keep_identity must be true or false")),
                };
                let log = json!({"token": token, "id": id, "when": if now { "now" } else { "next_start" }, "keep_identity": keep});
                Prepared::new(Access::Change(RESTORE), log, move |c| self.restore(c, &token, &id, now, keep).map(text))
            }
            "Describe" => {
                let (text_in,): (String,) = args(body)?;
                let v: Value = serde_json::from_str(&text_in).map_err(|_| HelperError::invalid("request must be a JSON object"))?;
                let id = points::check_id(&v["id"])?;
                Prepared::new(Access::Open, json!({"id": id}), move |_| self.describe(&id).map(text))
            }
            "BootOnce" => {
                let (v, token) = request(body)?;
                let id = match v["id"].as_str() {
                    Some("current") => "current".to_string(),
                    _ => points::check_id(&v["id"])?,
                };
                Prepared::new(Access::Change(BOOT_ONCE), json!({"token": token, "id": id}), move |c| {
                    self.boot_once(c, &token, &id).map(text)
                })
            }
            "Configure" => {
                let (v, _) = request(body)?;
                let settings = points::check_settings(&v["settings"])?;
                Prepared::new(Access::Change(CONFIGURE), json!({"settings": settings}), move |_| {
                    self.configure(&settings).map(text)
                })
            }
            "CancelRestore" => {
                let (token,): (String,) = args(body)?;
                check_token(&token)?;
                Prepared::new(Access::Change(RESTORE), json!({}), move |_| {
                    let _lock = JobLock::take(&self.cfg, SHORT_WAIT)?;
                    self.points().cancel_pending().map(Reply::Bool)
                })
            }
            "Cancel" => {
                let (token,): (String,) = args(body)?;
                let shown = super::brief(&token);
                Prepared::new(Access::Stop, json!({"token": shown}), move |c| {
                    Ok(Reply::Bool(self.cancel(&token, c.uid)))
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::Verdict;
    use crate::runner::{Output, Tool};
    use crate::testing::{fail, ok, temp_root, Bench, ClosedGate, MockBus, MockRunner, OpenGate, TempRoot};
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    const EXT4: &str = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n";
    const BTRFS: &str = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n3 1 0:20 /@restore /var/lib/nfua-restore/snapshots rw - btrfs /dev/sda1 rw\n";
    const GIG: u64 = 1 << 30;
    const SNAPS: &str = "/var/lib/nfua-restore/snapshots";

    fn root(tag: &str, mounts: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write("/proc/1/mountinfo", mounts);
        r.write("/proc/sys/kernel/osrelease", "7.0.0-1-generic\n");
        r.write("/etc/nfua-restore/restore.json", "{\"enabled\": true}");
        r.write("/etc/fstab", "UUID=aa / ext4 defaults 0 1\n");
        r.write("/home/x", "");
        r.write("/usr/lib/systemd/system/nfua-restore-boot.service", "");
        r
    }

    /// A small system tree, as rsync or btrfs would leave it.
    fn fill(dir: &Path) {
        for (f, t) in [
            ("etc/fstab", "UUID=aa / ext4 defaults 0 1\n"),
            ("usr/bin/x", ""),
            ("boot/vmlinuz-7.0.0-1-generic", ""),
            ("var/lib/dpkg/status", "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.2\n\nPackage: old\nStatus: deinstall ok config-files\nVersion: 1\n"),
        ] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
    }

    fn system() -> Arc<MockRunner> {
        MockRunner::new(|t, a| match (t, a[0]) {
            (Tool::Rsync, _) => {
                fill(Path::new(a[a.len() - 1]));
                ok("  10  50%  1MB/s\rNumber of files: 1,000\nTotal file size: 5,000 bytes\n")
            }
            (Tool::Btrfs, "subvolume") if a[1] == "snapshot" => {
                fill(Path::new(a[4]));
                ok("")
            }
            (Tool::Btrfs, "subvolume") if a[1] == "list" => ok("ID 5 gen 1 top level 5 path @/var/lib/machines/x\n"),
            (Tool::Btrfs, "subvolume") if a[1] == "delete" => {
                std::fs::remove_dir_all(a[2]).unwrap();
                ok("")
            }
            (Tool::Du, _) => ok("4096\t/x\n"),
            (Tool::Blkid, _) => ok("DEVNAME=/dev/sda1\nUUID=AA\nTYPE=ext4\n"),
            _ => ok(""),
        })
    }

    struct Rig {
        b: Bench,
        svc: Arc<Restore>,
        free: Arc<AtomicU64>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    fn rig_with(r: &TempRoot, run: Arc<MockRunner>, answer: std::result::Result<Verdict, String>, gate: Arc<dyn crate::polkit::Gate>) -> Rig {
        let free = Arc::new(AtomicU64::new(100 * GIG));
        let f = free.clone();
        let mut svc = Restore::new(r.config(), run);
        svc.disk = Arc::new(move || Ok((200 * GIG, f.load(Ordering::Relaxed))));
        let svc = Arc::new(svc);
        let bus = MockBus::new(true);
        svc.connect(bus.clone());
        let seen = bus.seen.clone();
        Rig { b: Bench::with(&r.config(), svc.clone(), answer, gate), svc, free, seen }
    }

    fn rig(r: &TempRoot, run: Arc<MockRunner>) -> Rig {
        rig_with(r, run, Ok(Verdict::Authorized), Arc::new(OpenGate))
    }

    fn req(v: Value) -> (String,) {
        (v.to_string(),)
    }

    fn create(g: &Rig) -> String {
        let m = g.b.json("Create", &req(json!({"token": "t1", "description": "Before  a\nchange"})));
        assert_eq!((&m["description"], &m["type"], &m["complete"]), (&json!("Before a change"), &json!("Manual"), &json!(true)));
        m["id"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_copy_is_made_listed_and_deleted() {
        let r = root("rs-copy", EXT4);
        let run = system();
        let g = rig(&r, run.clone());
        let id = create(&g);
        assert_eq!(
            *g.seen.lock().unwrap(),
            ["t1 authorize 0", "t1 prepare 0", "t1 copy 0", "t1 copy 50", "t1 done 100"]
        );
        // The copy is root's alone, the index is for everybody.
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| std::fs::metadata(r.path(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(SNAPS), mode(&format!("{SNAPS}/{id}"))), (0o700, 0o700));
        let index = format!("/var/lib/nfua-restore/points/{id}");
        assert_eq!(mode(&format!("{index}/point.json")), 0o644);
        assert_eq!(r.read(&format!("{index}/packages.tsv")), "bash:amd64\t5.2\n");
        let m: Value = serde_json::from_str(&r.read(&format!("{index}/point.json"))).unwrap();
        assert_eq!((&m["files"], &m["kernels"]), (&json!(1000), &json!(["7.0.0-1-generic"])));
        let rsync = run.lines().into_iter().find(|l| l.starts_with("Rsync")).unwrap();
        assert!(rsync.contains("--exclude=/home/*") && rsync.contains("--exclude=/var/lib/nfua-restore/*"));
        assert!(!rsync.contains("--link-dest") && !rsync.contains("--delete"));
        // The next one links to it.
        let second = create(&g);
        assert_ne!(id, second);
        assert!(run.lines().iter().any(|l| l.contains(&format!("--link-dest={}", r.path(&format!("{SNAPS}/{id}/root")).display()))));
        let p = g.b.json("Pin", &req(json!({"token": "t", "id": id, "pinned": true})));
        assert_eq!(p["pinned"], true);
        let d = g.b.json("Delete", &req(json!({"token": "t", "ids": [id, "20200101-000000"]})));
        assert_eq!(d, json!({"deleted": [id], "missing": ["20200101-000000"]}));
        assert!(!r.path(&format!("{SNAPS}/{id}")).exists() && !r.path(&index).exists());
        assert!(r.path(&format!("{SNAPS}/{second}/root/etc")).exists());
        assert_eq!(g.b.error("Pin", &req(json!({"token": "t", "id": id, "pinned": true}))), "NotFound");
    }

    #[test]
    fn a_btrfs_point_is_a_read_only_snapshot() {
        let r = root("rs-btrfs", BTRFS);
        let run = system();
        let g = rig(&r, run.clone());
        assert_eq!(g.b.json("GetInfo", &())["engine"], "btrfs");
        let id = create(&g);
        let snap = r.path(&format!("{SNAPS}/{id}"));
        let sub = snap.join("snapshot");
        assert!(run.lines().contains(&format!("Btrfs subvolume snapshot -r {} {}", r.path("/").display(), sub.display())));
        // The full record sits next to the snapshot, root's alone.
        let info: Value = serde_json::from_str(&std::fs::read_to_string(snap.join("info.json")).unwrap()).unwrap();
        assert_eq!((&info["schema"], &info["id"], &info["subvol"]["ro"]), (&json!(2), &json!(id), &json!(true)));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(snap.join("info.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&snap).unwrap().permissions().mode() & 0o777, 0o700);
        let m: Value = serde_json::from_str(&r.read(&format!("/var/lib/nfua-restore/points/{id}/point.json"))).unwrap();
        assert_eq!(m["nested_subvolumes"], json!(["var/lib/machines/x"]));
        g.b.json("Delete", &req(json!({"token": "t", "ids": [id]})));
        assert!(!snap.exists());
        // Personal files inside the system's subvolume: refused.
        r.write("/proc/1/mountinfo", "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n");
        assert_eq!(g.b.error("Create", &req(json!({"token": "t", "description": "x"}))), "Refused");
    }

    #[test]
    fn half_made_points_never_stay() {
        let r = root("rs-half", EXT4);
        for (script, want) in [
            // The program fails; it copies something that is not a system.
            (MockRunner::new(|t, _| if t == Tool::Rsync { fail("io error") } else { ok("") }), "Failed"),
            (MockRunner::new(|_, _| ok("")), "Failed"),
            (MockRunner::new(|_, _| Err("no such program".into())), "Failed"),
        ] {
            let g = rig(&r, script);
            assert_eq!(g.b.error("Create", &req(json!({"token": "t", "description": "x"}))), want);
            assert_eq!(std::fs::read_dir(r.path(SNAPS)).unwrap().count(), 0);
            assert_eq!(g.b.json("GetInfo", &())["busy"], false);
        }
        // Vanished files are normal.
        let run = MockRunner::new(|t, a| {
            if t == Tool::Rsync {
                fill(Path::new(a[a.len() - 1]));
                return Ok(Output { ok: false, code: Some(24), ..Output::default() });
            }
            ok("")
        });
        create(&rig(&r, run));
    }

    #[test]
    fn the_disk_is_never_filled() {
        let r = root("rs-space", EXT4);
        let run = system();
        let g = rig(&r, run.clone());
        let auto = g.b.json("Create", &req(json!({"token": "t", "description": "a", "type": "Update"})));
        let manual = create(&g);
        // No room: the automatic point is given up, the user's own one is not.
        g.free.store(10 * GIG, Ordering::Relaxed);
        assert_eq!(g.b.error("Create", &req(json!({"token": "t", "description": "x"}))), "NoSpace");
        assert!(!r.path(&format!("{SNAPS}/{}", auto["id"].as_str().unwrap())).exists());
        assert!(r.path(&format!("{SNAPS}/{manual}")).exists());
        // Space runs out while the copy is made.
        g.free.store(100 * GIG, Ordering::Relaxed);
        let free = g.free.clone();
        let run = MockRunner::new(move |t, a| {
            if t == Tool::Rsync {
                fill(Path::new(a[a.len() - 1]));
                free.store(GIG, Ordering::Relaxed);
            }
            ok("")
        });
        let mut svc = Restore::new(r.config(), run);
        svc.disk = g.svc.disk.clone();
        let b = Bench::new(&r.config(), Arc::new(svc));
        assert_eq!(b.error("Create", &req(json!({"token": "t", "description": "x"}))), "NoSpace");
        assert_eq!(std::fs::read_dir(r.path(SNAPS)).unwrap().count(), 1);
    }

    #[test]
    fn only_the_callers_own_job_can_be_cancelled() {
        let r = root("rs-cancel", EXT4);
        let slot: Arc<Mutex<Option<Arc<Restore>>>> = Arc::default();
        let s = slot.clone();
        // While the copy runs: a stranger cannot stop it, a second job is refused, the owner can.
        let run = MockRunner::new(move |t, a| {
            if t == Tool::Rsync {
                fill(Path::new(a[a.len() - 1]));
                let svc = s.lock().unwrap().clone().unwrap();
                assert!(!svc.cancel("t1", 1001) && !svc.cancel("other", 1000));
                assert!(svc.jobs().running.is_some());
                assert!(svc.cancel("t1", 1000));
            }
            ok("")
        });
        let g = rig(&r, run);
        *slot.lock().unwrap() = Some(g.svc.clone());
        assert_eq!(g.b.error("Create", &req(json!({"token": "t1", "description": "x"}))), "Cancelled");
        assert_eq!(std::fs::read_dir(r.path(SNAPS)).unwrap().count(), 0);
        assert_eq!(g.b.call("Cancel", &("t1",)).unwrap().reply, Reply::Bool(false));
        // Cancelled while the password prompt was open: it never starts.
        let c = crate::testing::caller(50);
        g.svc.asking("Create", &json!({"token": "w"}), &c, true);
        assert_eq!(g.b.call("Cancel", &("w",)).unwrap().reply, Reply::Bool(true));
        assert_eq!(g.svc.claim("w", 1000, "Create").err().unwrap().kind, Kind::Cancelled);
        // A running job answers Busy before any password.
        g.svc.asking("Create", &json!({"token": "w"}), &c, true);
        let held = g.svc.claim("w", 1000, "Create").unwrap();
        let asked = g.b.auth.asked.lock().unwrap().len();
        assert_eq!(g.b.error("Create", &req(json!({"token": "x", "description": "x"}))), "Busy");
        assert_eq!(g.b.auth.asked.lock().unwrap().len(), asked);
        assert_eq!(g.b.json("GetInfo", &())["job"]["op"], "Create");
        drop(held);
        *slot.lock().unwrap() = None;
        // A job of the timer or the package manager holds the same lock.
        let lock = JobLock::take(&r.config(), Duration::ZERO).unwrap();
        assert_eq!(g.b.error("Create", &req(json!({"token": "x", "description": "x"}))), "Busy");
        drop(lock);
        assert!(g.svc.jobs().waiting.is_empty());
    }

    #[test]
    fn a_restore_is_only_scheduled() {
        let r = root("rs-sched", EXT4);
        let run = system();
        let g = rig(&r, run.clone());
        let id = create(&g);
        let ask = req(json!({"token": "t", "id": id}));
        let v = g.b.json("Restore", &ask);
        assert_eq!((&v["restart_needed"], &v["pending"]["id"], &v["pending"]["by_uid"]), (&json!(true), &json!(id), &json!(1000)));
        assert!(run.lines().contains(&"Systemctl enable nfua-restore-boot.service".to_string()));
        assert!(!run.lines().iter().any(|l| l.contains("--delete") || l.contains("reboot")));
        assert_eq!(g.b.json("GetInfo", &())["pending"]["id"], json!(id));
        assert_eq!(g.b.call("CancelRestore", &("t",)).unwrap().reply, Reply::Bool(true));
        assert_eq!(g.b.call("CancelRestore", &("t",)).unwrap().reply, Reply::Bool(false));
        // Deleting a scheduled point takes the schedule with it.
        g.b.json("Restore", &ask);
        g.b.json("Delete", &req(json!({"token": "t", "ids": [id]})));
        assert!(!r.path("/var/lib/nfua-restore/pending.json").exists());
        assert_eq!(g.b.error("Restore", &ask), "NotFound");
    }

    #[test]
    fn points_that_would_not_start_are_refused() {
        let r = root("rs-bad", &format!("{EXT4}2 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n"));
        r.write("/boot/vmlinuz-7.0.0-1-generic", "");
        r.write("/boot/initrd.img-7.0.0-1-generic", "");
        r.write("/boot/grub/grub.cfg", "menuentry 'NFUA' {}\n");
        let run = MockRunner::new(|t, a| match (t, a[0]) {
            (Tool::Rsync, _) => {
                let dst = Path::new(a[a.len() - 1]);
                if dst.to_string_lossy().contains(".nfua-boot-archive") {
                    std::fs::create_dir_all(dst.join("grub")).unwrap();
                    std::fs::write(dst.join("vmlinuz-7.0.0-1-generic"), "").unwrap();
                    std::fs::write(dst.join("initrd.img-7.0.0-1-generic"), "").unwrap();
                    std::fs::write(dst.join("grub/grub.cfg"), "menuentry 'NFUA' {}\n").unwrap();
                } else {
                    fill(dst);
                }
                ok("  10  50%  1MB/s\rNumber of files: 1,000\nTotal file size: 5,000 bytes\n")
            }
            (Tool::Du, _) => ok("4096\t/x\n"),
            (Tool::Blkid, _) => ok("DEVNAME=/dev/sda1\nUUID=AA\nTYPE=ext4\n"),
            _ => ok(""),
        });
        let g = rig(&r, run);
        let id = create(&g);
        let tree = format!("{SNAPS}/{id}/root");
        let ask = req(json!({"token": "t", "id": id}));
        // Archived /boot kernels are recorded in point.json metadata.
        let m: Value = serde_json::from_str(&r.read(&format!("/var/lib/nfua-restore/points/{id}/point.json"))).unwrap();
        assert_eq!(m["kernels"], json!(["7.0.0-1-generic"]));
        // The kernel saved with the point has no modules in it.
        assert_eq!(g.b.error("Restore", &ask), "Refused");
        r.write(&format!("{tree}/usr/lib/modules/7.0.0-1-generic/modules.dep"), "");
        // Empty boot archive fails closed!
        std::fs::remove_file(r.path(&format!("{SNAPS}/{id}/.nfua-boot-archive/vmlinuz-7.0.0-1-generic"))).unwrap();
        assert_eq!(g.b.error("Restore", &ask), "Refused");
        r.write(&format!("{SNAPS}/{id}/.nfua-boot-archive/vmlinuz-7.0.0-1-generic"), "");
        // A drive that is gone; fine again when it may be missing or today's table knows better.
        r.write(&format!("{tree}/etc/fstab"), "UUID=aa / ext4 defaults 0 1\nUUID=gone /data ext4 defaults 0 2\n");
        assert_eq!(g.b.error("Restore", &ask), "Refused");
        r.write("/etc/fstab", "UUID=aa / ext4 defaults 0 1\nUUID=AA /data ext4 defaults 0 2\n");
        g.b.json("Restore", &ask);
        std::fs::remove_dir_all(r.path(&format!("{tree}/var/lib/dpkg"))).unwrap();
        assert_eq!(g.b.error("Restore", &ask), "Damaged");
        fill(&r.path(&tree));
        // No boot step, no schedule.
        std::fs::remove_file(r.path("/var/lib/nfua-restore/pending.json")).unwrap();
        std::fs::remove_file(r.path("/usr/lib/systemd/system/nfua-restore-boot.service")).unwrap();
        assert_eq!(g.b.error("Restore", &ask), "Failed");
        assert!(!r.path("/var/lib/nfua-restore/pending.json").exists());
    }

    #[test]
    fn settings_and_the_timer() {
        let r = root("rs-conf", EXT4);
        let run = system();
        let g = rig(&r, run.clone());
        let v = g.b.json("Configure", &req(json!({"token": "t", "settings": {"schedule": "daily"}})));
        assert_eq!((&v["settings"]["schedule"], &v["timer"]), (&json!("daily"), &json!({"enabled": true, "rc": 0})));
        assert!(r.read("/etc/systemd/system/nfua-restore-scheduled.timer.d/10-schedule.conf").contains("OnCalendar=daily"));
        let v = g.b.json("Configure", &req(json!({"token": "t", "settings": {"enabled": false}})));
        assert_eq!(v["timer"]["enabled"], false);
        assert_eq!(run.lines().last().unwrap(), "Systemctl disable --now nfua-restore-scheduled.timer");
        assert_eq!(g.b.error("Create", &req(json!({"token": "t", "description": "x"}))), "ProtectionOff");
        assert_eq!(g.b.json("Configure", &req(json!({"token": "t", "settings": {"keep_count": 3}})))["timer"], Value::Null);
    }

    #[test]
    fn old_points_are_pruned_but_never_pinned_or_scheduled_ones() {
        let r = root("rs-prune", EXT4);
        r.write("/etc/nfua-restore/restore.json", "{\"enabled\": true, \"keep_count\": 2}");
        let g = rig(&r, system());
        let a = create(&g);
        g.b.json("Pin", &req(json!({"token": "t", "id": a, "pinned": true})));
        let b = create(&g);
        g.b.json("Restore", &req(json!({"token": "t", "id": b})));
        let c = create(&g);
        let d = create(&g);
        let there = |id: &str| r.path(&format!("{SNAPS}/{id}")).exists();
        assert_eq!((there(&a), there(&b), there(&c), there(&d)), (true, true, false, true));
    }

    #[test]
    fn bad_requests_never_reach_the_prompt() {
        let r = root("rs-bad-req", EXT4);
        let run = system();
        let g = rig(&r, run.clone());
        for (m, v) in [
            ("Create", json!({"description": "x"})),
            ("Create", json!({"token": "a/b", "description": "x"})),
            ("Create", json!({"token": "t", "description": ""})),
            ("Create", json!({"token": "t", "description": "x", "type": "Undo"})),
            ("Create", json!({"token": "t", "description": "x", "pinned": "yes"})),
            ("Delete", json!({"token": "t", "ids": []})),
            ("Delete", json!({"token": "t", "ids": ["../../etc"]})),
            ("Delete", json!({"token": "t", "ids": ["20260101-000000/.."]})),
            ("Restore", json!({"token": "t", "id": "/"})),
            ("Pin", json!({"token": "t", "id": 5})),
            ("Configure", json!({"token": "t", "settings": {"extra_excludes": ["/etc"]}})),
        ] {
            assert_eq!(g.b.error(m, &req(v.clone())), "Invalid", "{m} {v}");
        }
        assert_eq!(g.b.error("Create", &("not json",)), "Invalid");
        assert_eq!(g.b.error("CancelRestore", &("a b",)), "Invalid");
        assert!(g.b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
    }

    #[test]
    fn a_snapshot_folder_that_is_a_link_refuses_every_job() {
        let r = root("rs-link", EXT4);
        r.write("/elsewhere/20260101-000000/root/etc/x", "keep");
        r.link(SNAPS, r.path("/elsewhere").to_str().unwrap());
        let g = rig(&r, system());
        assert_eq!(g.b.error("Create", &req(json!({"token": "t", "description": "x"}))), "Failed");
        assert_eq!(g.b.error("Delete", &req(json!({"token": "t", "ids": ["20260101-000000"]}))), "Failed");
        assert_eq!(r.read("/elsewhere/20260101-000000/root/etc/x"), "keep");
    }

    #[test]
    fn refused_callers_change_nothing() {
        let r = root("rs-deny", EXT4);
        let id = create(&rig(&r, system()));
        for (answer, gate, want) in [
            (Ok(Verdict::Denied), Arc::new(OpenGate) as Arc<dyn crate::polkit::Gate>, "NotAuthorized"),
            (Ok(Verdict::Dismissed), Arc::new(OpenGate), "Dismissed"),
            (Err("gone".to_string()), Arc::new(OpenGate), "NotAuthorized"),
            (Ok(Verdict::Authorized), Arc::new(ClosedGate), "AutomationSession"),
        ] {
            let run = system();
            let g = rig_with(&r, run.clone(), answer, gate);
            assert_eq!(g.b.error("Create", &req(json!({"token": "t", "description": "x"}))), want);
            assert_eq!(g.b.error("Delete", &req(json!({"token": "t", "ids": [id]}))), want);
            assert_eq!(g.b.error("Restore", &req(json!({"token": "t", "id": id}))), want);
            assert_eq!(g.b.error("Pin", &req(json!({"token": "t", "id": id, "pinned": true}))), want);
            assert_eq!(g.b.error("Configure", &req(json!({"token": "t", "settings": {"enabled": false}}))), want);
            assert_eq!(g.b.error("CancelRestore", &("t",)), want);
            assert!(run.lines().is_empty());
            assert!(g.svc.jobs().waiting.is_empty() && g.svc.jobs().running.is_none());
        }
        assert!(r.path(&format!("{SNAPS}/{id}/root/etc/fstab")).exists());
        assert!(!r.path("/var/lib/nfua-restore/pending.json").exists());
    }

    #[test]
    fn pin_configure_and_protected_delete_use_split_polkit_actions() {
        let r = root("rs-split-auth", EXT4);
        let g = rig(&r, system());
        let id_normal = create(&g);
        let id_pinned = create(&g);
        let id_pending = create(&g);

        // Pin uses io.github.nfuaos.restore.pin (not configure).
        g.b.auth.asked.lock().unwrap().clear();
        g.b.json("Pin", &req(json!({"token": "t", "id": id_pinned, "pinned": true})));
        assert_eq!(*g.b.auth.asked.lock().unwrap(), [(PIN.to_string(), true)]);

        // Configure uses io.github.nfuaos.restore.configure.
        g.b.auth.asked.lock().unwrap().clear();
        g.b.json("Configure", &req(json!({"token": "t", "settings": {"keep_count": 5}})));
        assert_eq!(*g.b.auth.asked.lock().unwrap(), [(CONFIGURE.to_string(), true)]);

        // Schedule pending restore on id_pending.
        g.b.json("Restore", &req(json!({"token": "t", "id": id_pending})));

        // Unpinned, non-pending delete uses io.github.nfuaos.restore.delete.
        g.b.auth.asked.lock().unwrap().clear();
        g.b.json("Delete", &req(json!({"token": "t", "ids": [id_normal]})));
        assert_eq!(*g.b.auth.asked.lock().unwrap(), [(DELETE.to_string(), true)]);

        // Deleting a pinned point escalates to io.github.nfuaos.restore.restore (auth_admin).
        g.b.auth.asked.lock().unwrap().clear();
        g.b.json("Delete", &req(json!({"token": "t", "ids": [id_pinned]})));
        assert_eq!(*g.b.auth.asked.lock().unwrap(), [(RESTORE.to_string(), true)]);

        // Deleting a pending-restore target escalates to io.github.nfuaos.restore.restore (auth_admin).
        g.b.auth.asked.lock().unwrap().clear();
        g.b.json("Delete", &req(json!({"token": "t", "ids": [id_pending]})));
        assert_eq!(*g.b.auth.asked.lock().unwrap(), [(RESTORE.to_string(), true)]);

        // TOCTOU defense: if elevated=false reaches delete() for a pinned or pending point, it refuses
        // and never implicitly cancels pending.json.
        let id_guard = create(&g);
        g.b.json("Restore", &req(json!({"token": "t", "id": id_guard})));
        let c = crate::testing::caller(50);
        g.svc.asking("Delete", &json!({"token": "t-toctou"}), &c, true);
        let err = g.svc.delete(&c, "t-toctou", std::slice::from_ref(&id_guard), false).unwrap_err();
        assert_eq!(err.kind, Kind::Refused);
        assert!(r.path("/var/lib/nfua-restore/pending.json").exists(), "pending.json must stay intact");
    }

    /// Copies files below `from` into `to`, skipping the store and the virtual folders.
    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).into_iter().flatten().flatten() {
            let (a, b) = (e.path(), to.join(e.file_name()));
            let t = e.file_type().unwrap();
            if t.is_dir() && !matches!(e.file_name().to_str(), Some("proc" | "run")) {
                copy_tree(&a, &b);
            } else if t.is_file() {
                std::fs::copy(&a, &b).unwrap();
            }
        }
    }

    /// A btrfs system whose `@` lives in the top level, with a kernel a snapshot can start.
    fn bootable(tag: &str) -> (TempRoot, Arc<MockRunner>, std::path::PathBuf) {
        let r = root(tag, "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n3 1 8:2 / /boot/efi rw - vfat /dev/sda2 rw\n");
        let top = r.path("/run/nfua-restore/top");
        fill(&top.join("@"));
        for (f, t) in [
            ("boot/initrd.img-7.0.0-1-generic", "i"),
            ("usr/lib/modules/7.0.0-1-generic/modules.dep", ""),
            ("etc/version", "v1"),
        ] {
            let p = top.join("@").join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
        r.write("/boot/grub/grub.cfg", "");
        r.write("/boot/efi/EFI/ubuntu/shimx64.efi", "");
        let run = MockRunner::new(|t, a| match (t, a.first().copied()) {
            (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
                copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
                ok("")
            }
            (Tool::Btrfs, Some("subvolume")) if a[1] == "delete" => {
                std::fs::remove_dir_all(a[2]).unwrap();
                ok("")
            }
            (Tool::Btrfs, Some("subvolume")) if a[1] == "list" => ok(""),
            (Tool::Cp, _) => {
                let (src, dst) = (Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
                if src.is_dir() { copy_tree(src, dst) } else { std::fs::copy(src, dst).map(drop).unwrap() }
                ok("")
            }
            (Tool::Lsinitramfs, _) => ok("scripts/local-bottom/nfua-snapshot-overlay\n"),
            (Tool::Blkid, _) if a.contains(&"value") && a.last() == Some(&"/dev/sda2") => ok("1A2B-3C4D\n"),
            (Tool::Blkid, _) if a.contains(&"value") => ok("5f0c0a1b-0000-4000-8000-00000000abcd\n"),
            (Tool::Blkid, _) => ok("UUID=AA\n"),
            _ => ok(""),
        });
        (r, run, top)
    }

    #[test]
    fn info_lists_the_new_methods_and_features() {
        let r = root("rs-info2", BTRFS);
        let g = rig(&r, system());
        let i = g.b.json("GetInfo", &());
        assert_eq!(i["version"], "1.1");
        assert_eq!(i["layout"], "v1");
        assert_eq!(i["boot"]["esp_env"], false);
        for f in ["instant-restore", "boot-once", "btrfs-v2", "keep-identity"] {
            assert!(i["features"].as_array().unwrap().contains(&json!(f)), "{f}");
        }
        for m in ["Describe", "BootOnce"] {
            assert!(INFO.methods.iter().any(|x| x.name == m), "{m}");
        }
    }

    #[test]
    fn describe_is_open_and_shows_what_changed() {
        let (r, run, top) = bootable("rs-describe");
        let id = create(&rig(&r, run.clone()));
        // Readable from a refused, automation session: it is the same data as the public index.
        let closed = rig_with(&r, run.clone(), Err("no polkit".into()), Arc::new(ClosedGate));
        std::fs::write(top.join("@/var/lib/dpkg/status"), "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.3\n").unwrap();
        r.write("/var/lib/dpkg/status", "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.3\n");
        let cache = closed.svc.points().store().unwrap().join(".nfua/initrd-cache.json");
        let _ = std::fs::remove_file(&cache);
        let d = closed.b.json("Describe", &req(json!({"id": id})));
        assert_eq!(d["info"]["id"], json!(id));
        assert_eq!(d["bootable"]["grub"], true, "{d}");
        assert_eq!(d["diff"]["changed"], json!([["bash:amd64", "5.2", "5.3"]]));
        // A read query writes nothing as root.
        assert!(!cache.exists(), "Describe never writes the initrd cache");
        assert_eq!(closed.b.error("Describe", &req(json!({"id": "20200101-000000"}))), "NotFound");
        assert_eq!(closed.b.error("Describe", &req(json!({"id": "../x"}))), "Invalid");
        // Open to everybody, so rate-limited: a flood gets Busy at once.
        let busy = (0..DESCRIBE_MAX).map(|_| closed.b.call("Describe", &req(json!({"id": id})))).filter(|r| r.is_err()).count();
        assert!(busy > 0);
        assert_eq!(closed.b.error("Describe", &req(json!({"id": id}))), "Busy");
    }

    #[test]
    fn boot_once_writes_the_one_time_entry_and_needs_an_esp() {
        let (r, run, _) = bootable("rs-bootonce");
        let g = rig(&r, run.clone());
        let id = create(&g);
        let v = g.b.json("BootOnce", &req(json!({"token": "b1", "id": id})));
        assert_eq!(v["entry"], json!(format!("nfua-snap-{id}")));
        let env = crate::bootmenu::esp_env(&r.config()).unwrap();
        assert_eq!(env.get("nfua_next"), Some(format!("nfua-snap-{id}").as_str()));
        assert!(r.read(crate::bootmenu::GRUB_CFG).contains(&format!("--id nfua-snap-{id} ")));
        // "Go back to the current system" clears it.
        g.b.json("BootOnce", &req(json!({"token": "b2", "id": "current"})));
        assert_eq!(crate::bootmenu::esp_env(&r.config()).unwrap().get("nfua_next"), Some(""));
        // An automation session or a refused password changes nothing.
        crate::bootmenu::esp_boot_once(&r.config(), "nfua-snap-20200101-000000").unwrap();
        for (answer, gate, want) in crate::testing::refusals() {
            let g2 = rig_with(&r, run.clone(), answer, gate);
            assert_eq!(g2.b.error("BootOnce", &req(json!({"token": "b3", "id": "current"}))), want);
        }
        assert_eq!(crate::bootmenu::esp_env(&r.config()).unwrap().get("nfua_next"), Some("nfua-snap-20200101-000000"));
        // BIOS: no ESP block, not supported.
        std::fs::remove_dir_all(r.path("/boot/efi/EFI")).unwrap();
        assert_eq!(g.b.error("BootOnce", &req(json!({"token": "b4", "id": id}))), "NotSupported");
    }

    #[test]
    fn an_instant_restore_needs_a_quiet_package_manager_then_needs_one_restart() {
        let (r, run, top) = bootable("rs-now");
        let g = rig(&r, run.clone());
        let id = create(&g);
        std::fs::write(top.join("@/etc/version"), "broken").unwrap();
        // apt holds its lock: refused, nothing changed, no restore scheduled.
        r.write("/var/lib/dpkg/lock-frontend", "");
        let f = std::fs::OpenOptions::new().read(true).write(true).open(r.path("/var/lib/dpkg/lock-frontend")).unwrap();
        // SAFETY: an all-zero value is valid for this plain C struct.
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as libc::c_short;
        use std::os::fd::AsRawFd;
        // SAFETY: a valid descriptor and lock description for the call.
        assert_eq!(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &mut fl) }, 0);
        assert_eq!(g.b.error("Restore", &req(json!({"token": "n1", "id": id, "when": "now"}))), "Refused");
        assert_eq!(std::fs::read_to_string(top.join("@/etc/version")).unwrap(), "broken");
        drop(f);
        assert_eq!(g.b.error("Restore", &req(json!({"token": "n1", "id": id, "when": "later"}))), "Invalid");
        let v = g.b.json("Restore", &req(json!({"token": "n2", "id": id, "when": "now"})));
        assert_eq!((&v["done"], &v["restart_needed"]), (&json!(true), &json!(true)), "{v}");
        let undo = v["undo_id"].as_str().unwrap();
        assert_eq!(v["undo_label"], json!(format!("@broken-{undo}")));
        assert_eq!(std::fs::read_to_string(top.join("@/etc/version")).unwrap(), "v1");
        assert!(top.join("@/var/lib/nfua-restore/last-result.json").is_file());
        assert!(!r.path("/var/lib/nfua-restore/pending.json").exists(), "nothing left for the next start");
        // The copy engine has no instant restore.
        let e = root("rs-now-ext4", EXT4);
        let g = rig(&e, system());
        let id = create(&g);
        assert_eq!(g.b.error("Restore", &req(json!({"token": "n3", "id": id, "when": "now"}))), "Refused");
    }

    /// While the swap runs, apt's and dpkg's own locks are held: no package run can start in between.
    /// A nested-subvolume listing that fails, or a separate /boot, refuses (never "probably fine").
    #[test]
    fn an_instant_restore_holds_the_package_locks_and_fails_closed() {
        let (r, base, top) = bootable("rs-now-locks");
        let lock = r.path("/var/lib/dpkg/lock-frontend");
        let seen_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen, l) = (seen_held.clone(), lock.clone());
        let run = MockRunner::new(move |t, a| {
            if t == Tool::Btrfs && a.first() == Some(&"subvolume") && a.get(1) == Some(&"snapshot") && !a.contains(&"-r") {
                // The staging snapshot: what another apt would find right now.
                use std::os::fd::AsRawFd;
                let f = std::fs::OpenOptions::new().read(true).write(true).open(&l).unwrap();
                // SAFETY: an all-zero value is valid for this plain C struct.
                let mut fl: libc::flock = unsafe { std::mem::zeroed() };
                fl.l_type = libc::F_WRLCK as libc::c_short;
                // SAFETY: a valid descriptor and lock description for the call.
                let rc = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &mut fl) };
                seen.store(rc != 0, Ordering::Relaxed);
            }
            base.respond(t, a)
        });
        let g = rig(&r, run);
        let id = create(&g);
        std::fs::write(top.join("@/etc/version"), "broken").unwrap();
        let v = g.b.json("Restore", &req(json!({"token": "n1", "id": id, "when": "now"})));
        assert_eq!(v["done"], true, "{v}");
        assert!(seen_held.load(Ordering::Relaxed), "dpkg's lock was held during the swap");
        // ... and given back afterwards.
        assert!(crate::store::PackageLocks::take(&r.config()).is_ok());
        // The nested subvolumes cannot be listed: refused, nothing changed.
        let (r2, base2, top2) = bootable("rs-now-nested");
        let failing = MockRunner::new(move |t, a| {
            if t == Tool::Btrfs && a.get(1) == Some(&"list") {
                return Ok(Output { ok: false, code: Some(1), stderr: "ERROR: can't access".into(), ..Output::default() });
            }
            base2.respond(t, a)
        });
        let g2 = rig(&r2, failing);
        let id2 = create(&g2);
        std::fs::write(top2.join("@/etc/version"), "broken").unwrap();
        let e = g2.b.error_text("Restore", &req(json!({"token": "n2", "id": id2, "when": "now"})));
        assert!(e.contains("could not be listed"), "{e}");
        assert_eq!(std::fs::read_to_string(top2.join("@/etc/version")).unwrap(), "broken");
        // A separate /boot: only at the next start.
        let r3 = root("rs-now-boot", "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n3 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n");
        let g3 = rig(&r3, system());
        let p = g3.svc.points();
        assert!(g3.svc.instant_ok(&p).err().unwrap().message.contains("separate partition"));
    }

    /// `keep_identity` of a scheduled restore is in pending.json, so every attempt honours it.
    #[test]
    fn a_scheduled_restore_keeps_the_callers_identity_choice() {
        let (r, run, _) = bootable("rs-keepid");
        let g = rig(&r, run);
        let id = create(&g);
        r.write("/usr/lib/systemd/system/nfua-restore-boot.service", "");
        let v = g.b.json("Restore", &req(json!({"token": "k1", "id": id, "when": "next_start", "keep_identity": false})));
        assert_eq!(v["pending"]["keep_identity"], false, "{v}");
        let pending: Value = serde_json::from_str(&r.read("/var/lib/nfua-restore/pending.json")).unwrap();
        assert_eq!(pending["keep_identity"], false);
    }

    /// A deleted snapshot never lingers in the boot menu.
    #[test]
    fn delete_rewrites_the_boot_menu() {
        let (r, run, _) = bootable("rs-del-menu");
        let g = rig(&r, run);
        let id = create(&g);
        assert!(r.read(crate::bootmenu::GRUB_CFG).contains(&format!("--id nfua-snap-{id} ")), "Create writes the menu");
        g.b.json("Delete", &req(json!({"token": "d1", "ids": [id]})));
        assert!(!r.read(crate::bootmenu::GRUB_CFG).contains(&format!("nfua-snap-{id}")), "Delete rewrites it");
    }

}
