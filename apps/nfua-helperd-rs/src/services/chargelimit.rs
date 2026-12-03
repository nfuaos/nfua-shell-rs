//! `io.github.nfuaos.ChargeLimit1`: how far the battery is charged.
//!
//! The value goes to the kernel's own files, is read back, and is kept for the boot unit that sets it
//! again at every start (the kernel forgets it).

use super::{args, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::runner::{Runner, Tool};
use crate::{safety, store, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zbus::message::Body;

const ACTION: &str = "io.github.nfuaos.chargelimit.set-limit";
const SERVICE_VERSION: &str = "1.2";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("SetChargeLimit", &[("percent", "u")], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "chargelimit",
    iface: "io.github.nfuaos.ChargeLimit1",
    path: "/io/github/nfuaos/ChargeLimit1",
    state_dir: "nfua-settings",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

const END: &str = "charge_control_end_threshold";
const START: &str = "charge_control_start_threshold";
/// The file of one laptop driver, used only without a standard one. It takes only two values.
const DRIVER_FILE: &str = "/sys/devices/platform/lg-laptop/battery_care_limit";
const DRIVER_VALUES: &[u32] = &[80, 100];

const UNIT_NAME: &str = "nfua-settings-charge-limit.service";
const LOCAL_UNIT: &str = "/etc/systemd/system/nfua-settings-charge-limit.service";
const PACKAGED_UNIT: &str = "/usr/lib/systemd/system/nfua-settings-charge-limit.service";
const WANTS: &str = "/etc/systemd/system/multi-user.target.wants/nfua-settings-charge-limit.service";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Standard,
    Driver,
}

impl Kind {
    /// As the clients know it.
    fn name(self) -> &'static str {
        if self == Kind::Standard { "standard" } else { "vendor" }
    }
}

fn number(p: &Path) -> Option<u32> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

fn put(p: &Path, n: u32) -> std::io::Result<()> {
    store::write_attr(p, &format!("{n}\n"))
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

pub struct ChargeLimit {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

impl ChargeLimit {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn find(&self) -> Option<(Kind, Vec<PathBuf>)> {
        let is = |d: &Path, f: &str, v: &str| {
            std::fs::read_to_string(d.join(f)).is_ok_and(|t| t.trim().eq_ignore_ascii_case(v))
        };
        let files: Vec<PathBuf> = safety::list(&self.cfg.path("/sys/class/power_supply"))
            .into_iter()
            .filter(|d| is(d, "type", "Battery") && !is(d, "scope", "Device"))
            .map(|d| d.join(END))
            .filter(|f| f.is_file())
            .collect();
        if !files.is_empty() {
            return Some((Kind::Standard, files));
        }
        let f = self.cfg.path(DRIVER_FILE);
        f.is_file().then(|| (Kind::Driver, vec![f]))
    }

    /// Full system paths, as the clients show them.
    fn names(&self, files: &[PathBuf]) -> Vec<String> {
        files.iter().map(|f| format!("/{}", f.strip_prefix(&self.cfg.root).unwrap_or(f).display()).replacen("//", "/", 1)).collect()
    }

    fn check(&self, percent: u32) -> Result<(Kind, Vec<PathBuf>)> {
        let Some((kind, files)) = self.find() else {
            return Err(HelperError::invalid("this computer has no battery charge limit"));
        };
        let ok = match kind {
            Kind::Standard => (20..=100).contains(&percent),
            Kind::Driver => DRIVER_VALUES.contains(&percent),
        };
        match (ok, kind) {
            (true, _) => Ok((kind, files)),
            (_, Kind::Standard) => Err(HelperError::invalid(format!("{percent} % is outside 20 to 100 %"))),
            _ => Err(HelperError::invalid(format!("this laptop's driver takes only 80 or 100, not {percent}"))),
        }
    }

    fn current(files: &[PathBuf]) -> Option<u32> {
        let v: Vec<Option<u32>> = files.iter().map(|f| number(f)).collect();
        v.first().copied().flatten().filter(|n| v.iter().all(|x| *x == Some(*n)))
    }

    /// Every file, or none: what was written comes back when a later one fails.
    fn write_all(&self, kind: Kind, files: &[PathBuf], percent: u32) -> Result<Vec<String>> {
        let (mut notes, mut done) = (Vec::new(), Vec::<(PathBuf, u32)>::new());
        let result = files.iter().try_for_each(|f| -> std::result::Result<(), String> {
            let start = f.with_file_name(START);
            // Some drivers refuse an end below the start.
            if let Some(old) = number(&start).filter(|s| kind == Kind::Standard && *s >= percent) {
                let low = percent.saturating_sub(5);
                put(&start, low).map_err(|e| format!("the start of charging could not be lowered: {e}"))?;
                done.push((start, old));
                notes.push(format!("start of charging lowered from {old} to {low} %"));
            }
            let old = number(f);
            let wrote = put(f, percent);
            done.extend(old.map(|o| (f.clone(), o)));
            wrote.map_err(|e| format!("the driver refused {percent} %: {e}"))?;
            match number(f) {
                Some(n) if n == percent => Ok(()),
                n => Err(format!("the driver reports {n:?} after {percent} was written")),
            }
        });
        match result {
            Ok(()) => Ok(notes),
            Err(e) => {
                for (f, old) in done.iter().rev() {
                    let _ = put(f, *old);
                }
                Err(HelperError::failed(e))
            }
        }
    }

    fn record(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir).join("charge-limit.json")
    }

    fn stored(&self) -> Option<u64> {
        serde_json::from_slice::<Value>(&std::fs::read(self.record()).ok()?).ok()?["limit"].as_u64()
    }

    fn unit(&self) -> &'static str {
        let there = |p: &str| self.cfg.path(p).is_file();
        if there(PACKAGED_UNIT) && !there(LOCAL_UNIT) { PACKAGED_UNIT } else { LOCAL_UNIT }
    }

    /// The package ships its boot unit switched off; the first kept limit switches it on. An
    /// administrator's choice after that (or a mask) is never undone.
    fn enable_unit(&self) -> std::result::Result<Option<String>, String> {
        if self.unit() != PACKAGED_UNIT || exists(&self.cfg.path(WANTS)) || exists(&self.cfg.path(LOCAL_UNIT)) {
            return Ok(None);
        }
        for words in [&["enable", UNIT_NAME][..], &["daemon-reload"]] {
            let o = self.runner.run(Tool::Systemctl, words)?;
            if !o.ok {
                return Err(o.why());
            }
        }
        Ok(Some(format!("boot unit {UNIT_NAME} enabled")))
    }

    fn info_json(&self) -> Value {
        let found = self.find();
        let (kind, files) = found.map_or((None, vec![]), |(k, f)| (Some(k), f));
        let choices: &[u32] = match kind {
            None => &[],
            Some(Kind::Standard) => &[100, 90, 80, 70, 60, 50],
            Some(Kind::Driver) => DRIVER_VALUES,
        };
        json!({
            "version": SERVICE_VERSION, "kind": kind.map(Kind::name), "files": self.names(&files),
            "current": Self::current(&files), "choices": choices, "stored": self.stored(), "unit": self.unit(),
        })
    }

    fn set(&self, percent: u32) -> Result<Value> {
        let (kind, files) = self.check(percent)?;
        let (first, previous) = (self.stored().is_none(), Self::current(&files));
        let mut notes = self.write_all(kind, &files, percent)?;
        let (d, t) = store::local_time(store::unix_now());
        let v = json!({"limit": percent, "kind": kind.name(), "time": format!("{d}T{t}")});
        let kept = store::ensure_dir(&self.cfg.state_dir(INFO.state_dir), 0o755)
            .and_then(|()| store::write_atomic(&self.record(), v.to_string().as_bytes(), 0o644));
        let (mut persisted, mut detail) = match kept {
            Ok(()) => (true, format!("kept for every start ({})", self.unit())),
            Err(e) => (false, format!("set now, but not kept for the next start: {e}")),
        };
        if persisted && first {
            match self.enable_unit() {
                Ok(n) => notes.extend(n),
                Err(e) => (persisted, detail) = (false, format!("the boot unit could not be enabled: {e}")),
            }
        }
        for n in notes {
            detail = format!("{detail}; {n}");
        }
        Ok(json!({
            "applied": percent, "previous": previous, "kind": kind.name(), "files": self.names(&files),
            "persisted": persisted, "detail": detail,
        }))
    }
}

impl Service for ChargeLimit {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            "GetInfo" => Prepared::new(Access::Open, json!({}), move |_| Ok(Reply::Text(self.info_json().to_string()))),
            "SetChargeLimit" => {
                let (percent,): (u32,) = args(body)?;
                self.check(percent)?;
                Prepared::new(Access::Change(ACTION), json!({"percent": percent}), move |_| {
                    self.set(percent).map(|v| Reply::Text(v.to_string()))
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ok, refusals, temp_root, Bench, MockRunner, TempRoot};

    const BAT: &str = "/sys/class/power_supply/BAT0";

    fn battery(tag: &str) -> (TempRoot, Arc<MockRunner>) {
        let r = temp_root(tag);
        r.write(&format!("{BAT}/type"), "Battery\n");
        r.write(&format!("{BAT}/{END}"), "100\n");
        r.write(&format!("{BAT}/{START}"), "90\n");
        // A mouse's battery is not the computer's.
        r.write("/sys/class/power_supply/hid/type", "Battery\n");
        r.write("/sys/class/power_supply/hid/scope", "Device\n");
        r.write(&format!("/sys/class/power_supply/hid/{END}"), "100\n");
        (r, MockRunner::new(|_, _| ok("")))
    }

    fn bench(r: &TempRoot, run: &Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())))
    }

    #[test]
    fn the_limit_is_written_kept_and_the_boot_unit_enabled_once() {
        let (r, run) = battery("cl-set");
        r.write(PACKAGED_UNIT, "[Unit]\n");
        let b = bench(&r, &run);
        let v = b.json("SetChargeLimit", &(80u32,));
        assert_eq!((&v["applied"], &v["previous"], &v["persisted"]), (&json!(80), &json!(100), &json!(true)));
        assert_eq!(v["files"], json!([format!("{BAT}/{END}")]));
        assert_eq!(r.read(&format!("{BAT}/{END}")), "80\n");
        assert_eq!(r.read(&format!("{BAT}/{START}")), "75\n");
        assert_eq!(r.read(&format!("/sys/class/power_supply/hid/{END}")), "100\n");
        assert_eq!(run.lines(), [format!("Systemctl enable {UNIT_NAME}"), "Systemctl daemon-reload".into()]);
        let i = b.json("GetInfo", &());
        assert_eq!((&i["kind"], &i["current"], &i["stored"]), (&json!("standard"), &json!(80), &json!(80)));
        b.json("SetChargeLimit", &(90u32,));
        assert_eq!(run.lines().len(), 2, "an administrator's later choice stays");
    }

    #[test]
    fn a_driver_that_does_not_take_the_value_gets_the_old_ones_back() {
        let (r, run) = battery("cl-undo");
        // The second battery's file cannot be written: it is read-only.
        let second = format!("/sys/class/power_supply/BAT1/{END}");
        r.write("/sys/class/power_supply/BAT1/type", "Battery\n");
        r.link(&second, "/dev/null");
        // A device file is no regular file: not a limit file at all.
        assert_eq!(bench(&r, &run).json("GetInfo", &())["files"], json!([format!("{BAT}/{END}")]));
        std::fs::remove_file(r.path(&second)).unwrap();
        r.write(&second, "100\n");
        let s = ChargeLimit::new(r.config(), run);
        let files = vec![r.path(&format!("{BAT}/{END}")), r.path("/sys/class/power_supply/BAT2/gone")];
        assert!(s.write_all(Kind::Standard, &files, 60).is_err());
        assert_eq!(r.read(&format!("{BAT}/{END}")), "100\n");
        assert_eq!(r.read(&format!("{BAT}/{START}")), "90\n");
    }

    #[test]
    fn wrong_values_never_reach_the_prompt() {
        let (r, run) = battery("cl-bad");
        let b = bench(&r, &run);
        for n in [0u32, 19, 101, u32::MAX] {
            assert_eq!(b.error("SetChargeLimit", &(n,)), "Invalid", "{n}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty());
        let r = temp_root("cl-none");
        assert_eq!(bench(&r, &run).error("SetChargeLimit", &(80u32,)), "Invalid");
        assert_eq!(bench(&r, &run).json("GetInfo", &())["kind"], Value::Null);
        r.write(DRIVER_FILE, "100\n");
        let b = bench(&r, &run);
        assert_eq!(b.error("SetChargeLimit", &(90u32,)), "Invalid");
        assert_eq!(b.json("SetChargeLimit", &(80u32,))["kind"], "vendor");
        assert_eq!(r.read(DRIVER_FILE), "80\n");
        assert!(run.lines().is_empty(), "no packaged unit: nothing to enable");
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let (r, run) = battery("cl-deny");
            let b = Bench::with(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetChargeLimit", &(80u32,)), kind);
            assert_eq!(r.read(&format!("{BAT}/{END}")), "100\n");
            assert!(!r.path("/var/lib/nfua-settings/charge-limit.json").exists());
        }
    }
}
