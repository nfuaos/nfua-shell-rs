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
const CONFIGURE: &str = "io.github.nfuaos.restore.configure";
const RESTORE: &str = "io.github.nfuaos.restore.restore";

const SERVICE_VERSION: &str = "1.0";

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
const JOBS: &[&str] = &["Create", "Delete", "Restore"];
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
}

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
        Self { cfg, runner, disk, jobs: Mutex::default(), bus: Mutex::default() }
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
        json!({
            "version": SERVICE_VERSION,
            "engine": p.kind.name(),
            "engine_why": p.why,
            "methods": ["Create", "Delete", "Pin", "Restore", "Configure", "CancelRestore", "Cancel"],
            "busy": job.is_some(),
            "job": job.map(|j| json!({"op": j.op, "phase": j.phase, "percent": j.percent})),
            "pending": p.pending(),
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
        slot.emit("done", 100.0, meta["id"].as_str().unwrap_or(""));
        Ok(meta)
    }

    fn delete(&self, c: &Caller, token: &str, ids: &[String]) -> Result<Value> {
        let _slot = self.claim(token, c.uid, "Delete")?;
        let p = self.points();
        let _lock = JobLock::take(&self.cfg, Duration::ZERO)?;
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
        }
        Ok(json!({"deleted": gone, "missing": missing}))
    }

    fn restore(&self, c: &Caller, token: &str, id: &str) -> Result<Value> {
        let _slot = self.claim(token, c.uid, "Restore")?;
        let p = self.points();
        let _lock = JobLock::take(&self.cfg, Duration::ZERO)?;
        Ok(json!({"pending": p.schedule(id, c.uid)?, "restart_needed": true}))
    }

    fn configure(&self, settings: &serde_json::Map<String, Value>) -> Result<Value> {
        let _lock = JobLock::take(&self.cfg, SHORT_WAIT)?;
        let now = points::save_settings(&self.cfg, settings)?;
        let timer = if settings.contains_key("schedule") || settings.contains_key("enabled") {
            self.points().apply_schedule(&now)?
        } else {
            Value::Null
        };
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
            "GetInfo" => Prepared::new(Access::Open, json!({}), move |_| Ok(text(self.info_json()))),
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
                Prepared::new(Access::Change(DELETE), json!({"token": token, "ids": ids}), move |c| {
                    self.delete(c, &token, &ids).map(text)
                })
            }
            "Pin" => {
                let (v, _) = request(body)?;
                let (id, pinned) = (points::check_id(&v["id"])?, flag(&v["pinned"])?);
                Prepared::new(Access::Change(CONFIGURE), json!({"id": id, "pinned": pinned}), move |_| {
                    let _lock = JobLock::take(&self.cfg, SHORT_WAIT)?;
                    self.points().set_pinned(&id, pinned).map(text)
                })
            }
            "Restore" => {
                let (v, token) = request(body)?;
                let id = points::check_id(&v["id"])?;
                Prepared::new(Access::Change(RESTORE), json!({"token": token, "id": id}), move |c| {
                    self.restore(c, &token, &id).map(text)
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
        assert!(run.lines().contains(&format!("Btrfs subvolume snapshot -r {} {}", r.path("/").display(), snap.display())));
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
        let g = rig(&r, system());
        let id = create(&g);
        let tree = format!("{SNAPS}/{id}/root");
        let ask = req(json!({"token": "t", "id": id}));
        // The kernel saved with the point has no modules in it.
        r.write(&format!("{SNAPS}/{id}/.nfua-boot-archive/vmlinuz-7.0.0-1-generic"), "");
        assert_eq!(g.b.error("Restore", &ask), "Refused");
        r.write(&format!("{tree}/usr/lib/modules/7.0.0-1-generic/modules.dep"), "");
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
}
