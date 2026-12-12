//! The restore point jobs that run without a caller on the bus:
//!
//! * `--restore-boot`: `nfua-restore-boot.service`, early at the start. Carries out the restore that
//!   `io.github.nfuaos.Restore1` scheduled in `pending.json`; nothing to do = an instant exit.
//! * `--restore-scheduled`: `nfua-restore-scheduled.timer`, a Scheduled point when the user chose a schedule.
//! * `--restore-apt-hook`: the package manager's `DPkg::Pre-Install-Pkgs` hook (protocol version 3 on
//!   standard input), a point before packages change. It never fails the package manager.
//!
//! State files (below `<state-dir>/nfua-restore`):
//!
//! * `pending.json` `{id, requested, by_uid, engine}`: written by Restore1, read and removed here.
//! * `running.json` = pending + `{attempt, started, undo_id}`: while a restore runs; found again after a
//!   power cut, the restore runs once more (at most 2 attempts).
//! * `last-result.json` `{id, ok, changed, undo_id, message, finished, requested, by_uid, attempt,
//!   interrupted_before, result_id, reboot}`: the outcome, for the restore window.
//! * `changes.log`: one line per restore.

use crate::points::{self, JobLock, Points, SKIP_PARAM};
use crate::runner::{Runner, Tool};
use crate::{store, Config};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How often a restore that keeps being interrupted is tried.
const ATTEMPTS: u64 = 2;
/// Package names that make a point a Driver point.
const DRIVER_PREFIXES: &[&str] = &[
    "nvidia-", "libnvidia-", "linux-modules-nvidia", "linux-image-", "linux-modules-", "linux-generic",
    "linux-signed", "firmware-", "linux-firmware", "xserver-xorg-video-", "mesa-",
];
/// The package manager's list is never larger than this.
pub const HOOK_INPUT_MAX: usize = 8 << 20;
const USER_STATE_MAX: u64 = 4096;

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Everything a job needs; the tests give stand-ins for all of it.
pub struct Job {
    pub cfg: Config,
    pub runner: Arc<dyn Runner>,
    pub disk: points::Disk,
    /// The environment the job was started with.
    pub env: Vec<(String, String)>,
    pub euid: u32,
    pub log: Log,
}

/// Names of an agent / automation session (hashed prefixes, see `agent_gate`) or a test harness.
fn automation(env: &[(String, String)]) -> bool {
    use nfua_common_rs::agent_gate;
    env.iter().any(|(k, v)| {
        agent_gate::is_agent_env_key(k.as_bytes())
            || agent_gate::is_family_env_key(k.as_bytes())
            || agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
            || matches!(k.as_str(), "NFUA_HARNESS" | "NFUA_NO_BUS" | "NFUA_HIDDEN_DISPLAY")
    })
}

/// The real path of `p`, or of the nearest folder above it that exists.
fn real(p: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut here = p.to_path_buf();
    loop {
        if let Ok(r) = fs::canonicalize(&here) {
            return tail.iter().rev().fold(r, |acc, n: &std::ffi::OsString| acc.join(n));
        }
        match (here.file_name().map(|n| n.to_os_string()), here.parent()) {
            (Some(n), Some(parent)) => {
                tail.push(n);
                here = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

impl Job {
    fn say(&self, text: &str) {
        (self.log)(text);
    }

    fn env(&self, key: &str) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn points(&self) -> Points {
        Points::new(&self.cfg, self.runner.clone(), self.disk.clone())
    }

    fn state(&self, name: &str) -> PathBuf {
        self.cfg.state_dir(points::STATE).join(name)
    }

    /// The last check before anything is written.
    ///
    /// * the real `/var/lib` only as root and never from an automation session;
    /// * the real system tree (`system`: a restore, a new point) only as root and never from an
    ///   automation session; a test root must not be `/`.
    pub fn guard(&self, system: bool) -> Result<(), String> {
        let real_root = real(&self.cfg.root) == Path::new("/");
        let real_state = real(&self.cfg.state_base).starts_with("/var/lib");
        let auto = automation(&self.env);
        if auto && real_state {
            return Err("refused: the real /var/lib is never changed from an automation session or test harness; \
                        give --state-dir a test folder"
                .into());
        }
        if auto && system && real_root {
            return Err("refused: the real system is never changed from an automation session or test harness".into());
        }
        if self.euid != 0 && (real_state || (system && real_root)) {
            return Err("refused: this job runs as root".into());
        }
        Ok(())
    }

    // ---------------------------------------------------------------------------------------------
    // --restore-boot
    // ---------------------------------------------------------------------------------------------

    /// Returns the exit code: 0 whenever the start can go on (also after a failed restore, which is
    /// written to last-result.json), 3 when the job was refused.
    pub fn boot(&self) -> i32 {
        let (pending, running) = (self.state("pending.json"), self.state("running.json"));
        if !pending.exists() && !running.exists() {
            // A swap that a power cut interrupted leaves its journal outside both roots (in the
            // snapshot store): found here even when neither root says a restore runs.
            match self.points().interrupted_journal() {
                Some(tx) => {
                    if let Err(why) = self.guard(true) {
                        self.say(&format!("nfua-restore: {why}"));
                        return 3;
                    }
                    if !self.resume_from_journal(&tx) {
                        return 0;
                    }
                }
                None => return self.promote_from_menu(),
            }
        }
        if let Err(why) = self.guard(true) {
            self.say(&format!("nfua-restore: {why}"));
            return 3;
        }
        let _lock = match JobLock::take(&self.cfg, Duration::from_secs(10)) {
            Ok(l) => l,
            Err(e) => {
                self.say(&format!("nfua-restore: {}", e.message));
                return 0;
            }
        };
        let res = self.boot_run();
        let Some(res) = res else { return 0 };
        if res["reboot"] == true {
            // SAFETY: `sync` has no preconditions.
            unsafe { libc::sync() };
            self.say("nfua-restore: restarting to start the restored system");
            if let Err(e) = self.runner.run(Tool::Systemctl, &["--no-block", "reboot"]) {
                self.say(&format!("nfua-restore: the restart could not be asked for: {e}"));
            }
        }
        0
    }

    /// Turn an interrupted journal into `running.json`, so the normal boot step finishes (or puts back)
    /// that swap. Counted in the journal: after `ATTEMPTS` + 1 discoveries it is left for the user.
    fn resume_from_journal(&self, tx: &Value) -> bool {
        let (Some(id), Some(undo)) = (tx["id"].as_str().filter(|i| points::is_id(i)), tx["undo_id"].as_str().filter(|u| points::is_id(u))) else {
            return false;
        };
        let seen = tx["discovered"].as_u64().unwrap_or(0) + 1;
        if let Err(e) = self.points().mark_journal(seen) {
            self.say(&format!("nfua-restore: the interrupted restore of {id} was found, but not marked: {}", e.message));
        }
        if seen > ATTEMPTS + 1 {
            self.say(&format!("nfua-restore: the interrupted restore of {id} keeps failing; left for System Restore (undo point {undo})"));
            return false;
        }
        self.say(&format!("nfua-restore: finishing the interrupted restore of {id} (phase {})", tx["phase"].as_str().unwrap_or("?")));
        let p = json!({"id": id, "undo_id": undo, "requested": tx["opened"].clone(), "by_uid": 0, "from": "journal", "attempt": seen.saturating_sub(1)});
        match points::write_json(&self.state("running.json"), &p, 0o644) {
            Ok(()) => true,
            Err(e) => {
                self.say(&format!("nfua-restore: {}", e.message));
                false
            }
        }
    }

    /// The boot menu's "restore it now" entry: the snapshot runs as an overlay (`nfua.snapshot.mode=
    /// promote`) and is made the system right away, with the emergency carry policy (state only, nothing
    /// from the possibly broken `@`). One more restart, and the broken `@` never started.
    pub fn promote_from_menu(&self) -> i32 {
        let cmdline = fs::read_to_string(self.cfg.path("/proc/cmdline")).unwrap_or_default();
        let words: Vec<&str> = cmdline.split_whitespace().collect();
        if !words.contains(&"nfua.snapshot.mode=promote") {
            return 0;
        }
        let Some(id) = words.iter().find_map(|w| w.strip_prefix("nfua.snapshot=")).filter(|i| points::is_id(i)) else {
            return 0;
        };
        let pts = self.points();
        let active = points::read_json(&self.cfg.path(points::TRIAL_FILE)).unwrap_or(Value::Null);
        let trial_ok = pts.trial.as_ref().is_some_and(|t| t.id == id && t.mode == "promote");
        // The root really is that snapshot: the tree id the initramfs saw is the one on record.
        let recorded = pts.get(id).and_then(|m| m["subvol"]["treeid"].as_u64());
        let tree_ok = recorded.is_none_or(|t| active["treeid"].as_u64() == Some(t));
        if !trial_ok || !tree_ok {
            self.say(&format!("nfua-restore: promote of {id} refused: the running system is not that snapshot"));
            return 0;
        }
        if let Err(why) = self.guard(true) {
            self.say(&format!("nfua-restore: {why}"));
            return 3;
        }
        let _lock = match JobLock::take(&self.cfg, Duration::from_secs(10)) {
            Ok(l) => l,
            Err(e) => {
                self.say(&format!("nfua-restore: {}", e.message));
                return 0;
            }
        };
        let log = |t: &str| self.say(&format!("nfua-restore: {t}"));
        let out = pts.restore_with(id, None, points::CarryPolicy::Emergency, &|_, _, _| {}, &log);
        let mut res = match out {
            Ok(r) => {
                if let Some(next) = &r.next_state_dir {
                    let mut v = r.result.clone();
                    v["finished"] = store::unix_now_f64().into();
                    v["by_uid"] = 0.into();
                    v["from"] = "boot-menu".into();
                    if let Err(e) = points::write_json(&next.join("last-result.json"), &v, 0o644) {
                        self.say(&format!("nfua-restore: {}", e.message));
                    }
                }
                r.result
            }
            Err(e) => json!({"id": id, "ok": false, "changed": false, "message": e.message}),
        };
        let msg = res["message"].as_str().unwrap_or("").to_string();
        self.say(&format!("nfua-restore: restore of {id} from the boot menu: {msg}"));
        res["reboot"] = (res["changed"] == true).into();
        if res["reboot"] == true {
            // SAFETY: `sync` has no preconditions.
            unsafe { libc::sync() };
            if let Err(e) = self.runner.run(Tool::Systemctl, &["--no-block", "reboot"]) {
                self.say(&format!("nfua-restore: the restart could not be asked for: {e}"));
            }
        }
        0
    }

    /// The boot step proper. `None` when there was nothing to do.
    pub fn boot_run(&self) -> Option<Value> {
        let interrupted_file = points::read_json(&self.state("running.json"));
        let interrupted = interrupted_file.is_some();
        let mut p = interrupted_file.or_else(|| points::read_json(&self.state("pending.json")))?;
        let id = p["id"].as_str().unwrap_or("").to_string();
        let cmdline = fs::read_to_string(self.cfg.path("/proc/cmdline")).unwrap_or_default();
        if cmdline.split_whitespace().any(|w| w == SKIP_PARAM) {
            self.say(&format!("nfua-restore: restore of {id} left pending (boot option {SKIP_PARAM})"));
            return Some(json!({"skipped": true, "id": id, "reboot": false}));
        }
        let now = store::unix_now_f64();
        let attempt = p["attempt"].as_u64().unwrap_or(0) + 1;
        p["attempt"] = attempt.into();
        p["started"] = now.into();
        if let Err(e) = points::write_json(&self.state("running.json"), &p, 0o644) {
            self.say(&format!("nfua-restore: {}; leaving restore pending", e.message));
            return Some(json!({
                "id": id,
                "ok": false,
                "changed": false,
                "undo_id": p["undo_id"].clone(),
                "message": format!("The restore did not start ({}). Nothing was changed.", e.message),
                "reboot": false,
            }));
        }
        let write_running = |p: &Value| {
            if let Err(e) = points::write_json(&self.state("running.json"), p, 0o644) {
                self.say(&format!("nfua-restore: {}", e.message));
            }
        };
        let _ = fs::remove_file(self.state("pending.json"));
        let undo_before = p["undo_id"].as_str().map(str::to_string);
        let mut next_state_dir = None;
        let mut res = if !points::is_id(&id) {
            json!({"id": id, "ok": false, "changed": false, "undo_id": null,
                   "message": "The restore did not start (the scheduled point is not a restore point id). Nothing was changed."})
        } else if attempt > ATTEMPTS {
            let undo = undo_before.clone().or_else(|| self.points().tx_undo_id(&id));
            let tail = match &undo {
                Some(u) => format!("Undo point {u} holds the system as it was before."),
                None => "Nothing was changed.".into(),
            };
            json!({"id": id, "ok": false, "changed": undo.is_some(), "undo_id": undo,
                   "message": format!("The restore was interrupted {ATTEMPTS} times and was given up. {tail}")})
        } else {
            let shared = RefCell::new(p.clone());
            let last = RefCell::new((String::new(), -10.0));
            let progress = |phase: &str, pc: f64, text: &str| {
                if phase == "undo-made" {
                    let mut s = shared.borrow_mut();
                    s["undo_id"] = text.into();
                    write_running(&s);
                    self.say(&format!("nfua-restore: undo point {text} made"));
                    return;
                }
                let mut l = last.borrow_mut();
                if l.0 != phase || pc >= l.1 + 5.0 || (pc >= 100.0 && l.1 < 100.0) {
                    *l = (phase.to_string(), pc);
                    let word = match phase {
                        "copy" => "Saving the current system (undo point)",
                        "restore" => "Restoring system files",
                        other => other,
                    };
                    self.say(&format!("nfua-restore: {word}: {pc:.0} %"));
                }
            };
            let log = |t: &str| self.say(&format!("nfua-restore: {t}"));
            let mut pts = self.points();
            // The caller's choice for this restore, kept for every attempt.
            if let Some(k) = p["keep_identity"].as_bool() {
                pts.settings.insert("keep_identity".into(), k.into());
            }
            let out = pts.restore(&id, undo_before.as_deref(), &progress, &log);
            p = shared.into_inner();
            match out {
                Ok(r) => {
                    next_state_dir = r.next_state_dir;
                    r.result
                }
                Err(e) => {
                    json!({"id": id, "ok": false, "changed": false, "undo_id": p["undo_id"].clone(),
                           "message": format!("The restore did not start ({}). Nothing was changed.", e.message)})
                }
            }
        };
        let finished = store::unix_now_f64();
        res["finished"] = finished.into();
        res["requested"] = p["requested"].clone();
        res["by_uid"] = p["by_uid"].clone();
        res["attempt"] = attempt.into();
        res["interrupted_before"] = interrupted.into();
        res["result_id"] = format!("{id}@{}", finished as u64).into();
        let here = self.cfg.state_dir(points::STATE);
        let place = next_state_dir.clone().unwrap_or_else(|| here.clone());
        if let Err(e) = points::write_json(&place.join("last-result.json"), &res, 0o644) {
            self.say(&format!("nfua-restore: {}", e.message));
        }
        for d in [&place, &here] {
            let _ = fs::remove_file(d.join("running.json"));
        }
        res["reboot"] = (res["changed"] == true).into();
        let msg = res["message"].as_str().unwrap_or("").to_string();
        self.say(&format!("nfua-restore: restore of {id}: {msg}"));
        Some(res)
    }

    // ---------------------------------------------------------------------------------------------
    // --restore-scheduled
    // ---------------------------------------------------------------------------------------------

    /// `Ok(meta)` of the new point, or `Err(why not)`.
    pub fn scheduled(&self) -> Result<Value, String> {
        let s = points::load_settings(&self.cfg);
        let period = match s.get("schedule").and_then(Value::as_str) {
            Some("daily") => 86_400.0,
            Some("weekly") => 7.0 * 86_400.0,
            _ => return Err("no schedule chosen".into()),
        };
        if s.get("enabled") != Some(&Value::Bool(true)) {
            return Err("system protection is off".into());
        }
        if self.gamemode_on() {
            return Err("Game Mode is on".into());
        }
        self.guard(true)?;
        let pts = self.points();
        if let Some(last) = pts.all().last() {
            if store::unix_now_f64() - last["time"].as_f64().unwrap_or(0.0) < period * 0.9 {
                return Err(format!("the newest point is recent enough ({})", last["id"].as_str().unwrap_or("")));
            }
        }
        let _lock = JobLock::take(&self.cfg, Duration::ZERO).map_err(|e| e.message)?;
        if self.state("running.json").exists() {
            return Err("a restore is running".into());
        }
        pts.create("Scheduled restore point", "Scheduled", false, &|_, _, _| {}, &|| false).map_err(|e| e.message)
    }

    /// The user of the active session on seat0 has Game Mode on. Read from logind's seat file and the
    /// user's own state file, without trusting the user's folder (no link anywhere, owner checked,
    /// small regular file only).
    pub fn gamemode_on(&self) -> bool {
        gamemode_on(&self.cfg)
    }
}

/// The user of the active session on seat0 has Game Mode on. Read from logind's seat file and the
/// user's own state file, without trusting the user's folder (no link anywhere, owner checked,
/// small regular file only).
pub fn gamemode_on(cfg: &Config) -> bool {
    {
        let seat = fs::read_to_string(cfg.path("/run/systemd/seats/seat0")).unwrap_or_default();
        let Some(uid) = seat.lines().find_map(|l| l.strip_prefix("ACTIVE_UID=")).and_then(|u| u.trim().parse::<u32>().ok())
        else {
            return false;
        };
        let read = || -> Option<Value> {
            use crate::dirfd::Dir;
            use std::ffi::OsStr;
            use std::io::Read;
            use std::os::fd::FromRawFd;
            let top = Dir::open(&cfg.path(&format!("/run/user/{uid}"))).ok()?;
            if top.stat().ok()?.st_uid != uid {
                return None;
            }
            let dir = top.sub(OsStr::new("nfua")).ok()?.sub(OsStr::new("gamemode")).ok()?;
            let name = c"state.json";
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
            // SAFETY: a valid folder descriptor and name; the new descriptor is owned by the File below.
            let fd = unsafe { libc::openat(dir.fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return None;
            }
            // SAFETY: a fresh descriptor that nothing else owns.
            let f = unsafe { fs::File::from_raw_fd(fd) };
            let m = f.metadata().ok()?;
            use std::os::unix::fs::MetadataExt;
            if !m.is_file() || m.uid() != uid || m.len() > USER_STATE_MAX {
                return None;
            }
            let mut buf = Vec::new();
            f.take(USER_STATE_MAX + 1).read_to_end(&mut buf).ok()?;
            serde_json::from_slice(&buf).ok()
        };
        read().is_some_and(|v| v["on"] == true)
    }
}

impl Job {
    // ---------------------------------------------------------------------------------------------
    // --restore-apt-hook
    // ---------------------------------------------------------------------------------------------

    /// Why no point is made before package changes; `None` = make one.
    fn skip_reason(&self, s: &serde_json::Map<String, Value>) -> Option<String> {
        if s.get("enabled") != Some(&Value::Bool(true)) {
            return Some("system protection is off".into());
        }
        if s.get("auto_before_changes") != Some(&Value::Bool(true)) {
            return Some("automatic points before changes are off".into());
        }
        if self.env("NFUA_RESTORE_SKIP") == Some("1") {
            return Some("the caller made its own restore point".into());
        }
        if self.state("running.json").exists() {
            return Some("a restore is running".into());
        }
        None
    }

    /// `Ok(meta)` of the new point, or `Err(why not)`. Quiet when protection is simply off.
    pub fn apt_hook(&self, input: &str) -> Result<Value, String> {
        let actions = parse_hook_input(input);
        if !actions.iter().any(|a| a.3 != "configure") {
            return Err("nothing is installed, updated or removed".into());
        }
        let s = points::load_settings(&self.cfg);
        if let Some(why) = self.skip_reason(&s) {
            return Err(why);
        }
        if let Err(why) = self.guard(true) {
            self.say(&format!("NFUA OS: no restore point made: {why}"));
            return Err(why);
        }
        let (kind, about) = label(&actions, self.env("NFUA_RESTORE_TYPE"), self.env("NFUA_RESTORE_DESCRIPTION"));
        self.say(&format!(
            "NFUA OS: making a restore point ({kind}) before the package changes. This can take a few minutes..."
        ));
        let made = (|| {
            let _lock = JobLock::take(&self.cfg, Duration::from_millis(50)).map_err(|e| e.message)?;
            let minutes = s.get("rate_minutes").and_then(Value::as_u64).unwrap_or(30);
            let pts = self.points();
            if minutes > 0 {
                let now = store::unix_now_f64();
                let recent = pts.all().into_iter().rev().find(|m| {
                    m["type"].as_str().is_some_and(|t| t != "Manual")
                        && now - m["time"].as_f64().unwrap_or(0.0) < (minutes * 60) as f64
                });
                if let Some(r) = recent {
                    let ago = (now - r["time"].as_f64().unwrap_or(now)) as u64 / 60;
                    return Err(format!(
                        "a restore point was made {ago} minutes ago ({})",
                        r["id"].as_str().unwrap_or("")
                    ));
                }
            }
            pts.create(&about, kind, false, &|_, _, _| {}, &|| false).map_err(|e| e.message)
        })();
        match &made {
            Ok(m) => self.say(&format!("NFUA OS: restore point {} made: {about}", m["id"].as_str().unwrap_or(""))),
            Err(why) => self.say(&format!("NFUA OS: no restore point made: {why}")),
        }
        made
    }
}

/// `(package, old, new, action)` from the package manager's Pre-Install-Pkgs list (version 2 or 3; a
/// version 1 list of .deb files counts as installs). Action: install, upgrade, downgrade,
/// reinstall, remove or configure.
pub fn parse_hook_input(text: &str) -> Vec<(String, String, String, &'static str)> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().is_none_or(|l| !l.starts_with("VERSION ")) {
        return lines
            .iter()
            .filter(|l| l.ends_with(".deb"))
            .map(|l| {
                let base = l.rsplit('/').next().unwrap_or(l);
                (base.split('_').next().unwrap_or(base).to_string(), "-".into(), "?".into(), "install")
            })
            .collect();
    }
    let Some(start) = lines.iter().position(|l| l.is_empty()) else { return Vec::new() };
    let mut out = Vec::new();
    for l in &lines[start + 1..] {
        let f: Vec<&str> = l.split_whitespace().collect();
        let (name, old, cmp, new, act) = match f.as_slice() {
            [n, o, c, nw, a] => (*n, *o, *c, *nw, *a),
            [n, o, _, _, c, nw, _, _, a] => (*n, *o, *c, *nw, *a),
            _ => continue,
        };
        let kind = match (act, old, cmp) {
            ("**CONFIGURE**", _, _) => "configure",
            ("**REMOVE**", _, _) => "remove",
            (_, "-", _) => "install",
            (_, _, "<") => "upgrade",
            (_, _, ">") => "downgrade",
            _ => "reinstall",
        };
        out.push((name.to_string(), old.to_string(), new.to_string(), kind));
    }
    out
}

fn names_list(items: &[&str]) -> String {
    let mut v: Vec<&str> = items.to_vec();
    v.sort();
    v.dedup();
    if v.len() <= 3 {
        return v.join(", ");
    }
    format!("{} and {} more", v[..3].join(", "), v.len() - 3)
}

/// `(type, description)` of a point before these package changes. The caller's labels win when valid.
pub fn label(
    actions: &[(String, String, String, &'static str)],
    kind: Option<&str>,
    about: Option<&str>,
) -> (&'static str, String) {
    let real: Vec<_> = actions.iter().filter(|a| a.3 != "configure").collect();
    let kind = match kind.and_then(|k| points::TYPES.iter().find(|t| **t == k)) {
        Some(t) if !matches!(*t, "Manual" | "Undo" | "Scheduled") => *t,
        _ if real.iter().any(|a| DRIVER_PREFIXES.iter().any(|p| a.0.starts_with(p))) => "Driver",
        _ if !real.is_empty() && real.iter().all(|a| a.3 == "upgrade") => "Update",
        _ => "Install",
    };
    let about = about.filter(|d| !d.trim().is_empty()).map(str::to_string).unwrap_or_else(|| {
        let parts: Vec<String> = [
            ("install", "installing"), ("upgrade", "updating"), ("downgrade", "downgrading"), ("remove", "removing"),
            ("reinstall", "reinstalling"),
        ]
        .iter()
        .filter_map(|(k, verb)| {
            let n: Vec<&str> = real.iter().filter(|a| a.3 == *k).map(|a| a.0.as_str()).collect();
            (!n.is_empty()).then(|| format!("{verb} {}", names_list(&n)))
        })
        .collect();
        if parts.is_empty() { "Before package changes".into() } else { format!("Before {}", parts.join("; ")) }
    });
    let about = points::clean_description(&Value::String(about)).unwrap_or_else(|_| "Before package changes".into());
    (kind, about)
}

#[cfg(test)]
mod tests;
