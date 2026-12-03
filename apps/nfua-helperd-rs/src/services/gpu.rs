//! `io.github.nfuaos.Gpu1`: the power limit of the graphics card.
//!
//! One whole number of watts within the card's own range, set now and kept in the one boot unit that
//! sets it. A unit of another form, or for another card, is left alone. Nothing else of the card is
//! ever changed.

use super::{args, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::runner::{Runner, Tool};
use crate::{read_optional, store, Config};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use zbus::message::Body;

const ACTION: &str = "io.github.nfuaos.gpu.set-power-limit";
const SERVICE_VERSION: &str = "1.2";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("SetPowerLimit", &[("watts", "u")], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "gpu",
    iface: "io.github.nfuaos.Gpu1",
    path: "/io/github/nfuaos/Gpu1",
    state_dir: "nfua-settings",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

const UNIT: &str = "/etc/systemd/system/gpu-power-limit.service";
const UNIT_NAME: &str = "gpu-power-limit.service";
const CONDITIONS: &[&str] = &[
    "ConditionPathExists=/dev/nvidiactl",
    "ConditionPathExists=/proc/driver/nvidia/gpus",
    "ConditionPathExists=/usr/bin/nvidia-smi",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    index: u32,
    /// As the card tool lists it (`00000000:2B:00.0`).
    bus: String,
    name: String,
    count: usize,
}

struct Limits {
    current: f64,
    default: f64,
    min: f64,
    max: f64,
}

/// The boot unit as it is now.
#[derive(Debug, PartialEq)]
enum Unit {
    Missing,
    /// Another form, another card, or every card of several.
    Foreign,
    /// The line this helper may edit, the watts in it, and the whole text.
    Ours { line: usize, watts: f64, text: String },
}

/// `00000000:2B:00.0` and `0000:2b:00.0` are one card: the name below `/sys/bus/pci/devices`.
fn normal_bus(bus: &str) -> String {
    let b = bus.trim().to_ascii_lowercase();
    match b.split_once(':') {
        Some((dom, rest)) if rest.matches(':').count() == 1 => match u32::from_str_radix(dom, 16) {
            Ok(d) => format!("{d:04x}:{rest}"),
            Err(_) => b,
        },
        _ => b,
    }
}

fn is_bus(bus: &str) -> bool {
    bus.len() <= 20 && bus.contains(':') && bus.bytes().all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
}

/// `ExecStart=.../nvidia-smi [-i CARD] -pl WATTS`: the card, the watts, and the text before them.
fn exec_line(line: &str) -> Option<(Option<&str>, f64, &str)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let program = words.first()?.strip_prefix("ExecStart=")?;
    let (card, watts) = match words[1..] {
        ["-pl", w] => (None, w),
        ["-i", c, "-pl", w] => (Some(c), w),
        _ => return None,
    };
    let number = watts.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if !program.ends_with("nvidia-smi") || !line.starts_with("ExecStart=") || !number {
        return None;
    }
    let head = line.trim_end().strip_suffix(watts)?;
    Some((card, watts.parse().ok()?, head))
}

/// The unit must not fail on a computer without the card: add the conditions that are missing.
fn with_conditions(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|l| l.trim() == "[Unit]") else {
        return format!("[Unit]\n{}\n\n{text}", CONDITIONS.join("\n"));
    };
    let next = lines[start + 1..].iter().position(|l| l.trim().starts_with('['));
    let mut end = next.map_or(lines.len(), |n| start + 1 + n);
    let missing: Vec<&str> =
        CONDITIONS.iter().copied().filter(|c| !lines[start..end].iter().any(|l| l.trim() == *c)).collect();
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    lines.splice(end..end, missing);
    lines.join("\n") + "\n"
}

fn new_unit(bus: &str, watts: u32) -> String {
    format!(
        "[Unit]\nDescription=Set the graphics card power limit (Settings > Display > Graphics)\n\
         After=nvidia-persistenced.service\nWants=nvidia-persistenced.service\n{}\n\n\
         [Service]\nType=oneshot\nExecStartPre=/usr/bin/nvidia-smi -i {bus} -pm 1\n\
         ExecStart=/usr/bin/nvidia-smi -i {bus} -pl {watts}\nRemainAfterExit=yes\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        CONDITIONS.join("\n")
    )
}

pub struct Gpu {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

impl Gpu {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn smi(&self, words: &[&str]) -> Result<String> {
        let o = self.runner.run(Tool::GpuSmi, words).map_err(HelperError::failed)?;
        if o.ok { Ok(o.stdout) } else { Err(HelperError::failed(format!("the card tool: {}", o.why()))) }
    }

    /// The card that drives the desktop, else the one with the lowest bus address.
    fn card(&self) -> Result<Card> {
        let text = self.smi(&["--query-gpu=index,pci.bus_id,name", "--format=csv,noheader"])?;
        let mut all: Vec<Card> = text
            .lines()
            .filter_map(|l| {
                let mut f = l.splitn(3, ',').map(str::trim);
                let (index, bus, name) = (f.next()?.parse().ok()?, f.next()?, f.next()?);
                is_bus(bus).then(|| Card { index, bus: bus.into(), name: name.into(), count: 0 })
            })
            .collect();
        all.sort_by_key(|c| normal_bus(&c.bus));
        let count = all.len();
        let screen = all.iter().position(|c| {
            let f = self.cfg.path(&format!("/sys/bus/pci/devices/{}/boot_vga", normal_bus(&c.bus)));
            std::fs::read_to_string(f).is_ok_and(|t| t.trim() == "1")
        });
        if count == 0 {
            return Err(HelperError::failed("the card tool lists no card"));
        }
        Ok(Card { count, ..all.swap_remove(screen.unwrap_or(0)) })
    }

    fn limits(&self, c: &Card) -> Result<Limits> {
        let query = "--query-gpu=power.limit,power.default_limit,power.min_limit,power.max_limit";
        let text = self.smi(&["-i", &c.bus, query, "--format=csv,noheader,nounits"])?;
        let n: Option<Vec<f64>> =
            text.lines().next().unwrap_or("").split(',').map(|x| x.trim().parse().ok().filter(|v: &f64| v.is_finite())).collect();
        match n.as_deref() {
            Some([current, default, min, max]) => {
                Ok(Limits { current: *current, default: *default, min: *min, max: *max })
            }
            _ => Err(HelperError::failed("the card tool gave no power limits")),
        }
    }

    fn unit(&self, c: &Card) -> Unit {
        let text = match read_optional(&self.cfg.path(UNIT)) {
            Ok(Some(t)) => t,
            Ok(None) => return Unit::Missing,
            Err(_) => return Unit::Foreign,
        };
        let found: Vec<(usize, Option<&str>, f64)> =
            text.lines().enumerate().filter_map(|(i, l)| exec_line(l).map(|(id, w, _)| (i, id, w))).collect();
        let [(line, id, watts)] = found[..] else { return Unit::Foreign };
        let mine = match id {
            Some(id) => id.parse().map_or_else(|_| normal_bus(id) == normal_bus(&c.bus), |n: u32| n == c.index),
            None => c.count == 1,
        };
        if mine { Unit::Ours { line, watts, text } } else { Unit::Foreign }
    }

    fn info_json(&self) -> Result<Value> {
        let c = self.card()?;
        let l = self.limits(&c)?;
        let (state, watts) = match self.unit(&c) {
            Unit::Missing => ("missing", None),
            Unit::Foreign => ("foreign", None),
            Unit::Ours { watts, .. } => ("ours", Some(watts)),
        };
        Ok(json!({
            "version": SERVICE_VERSION,
            "limits": {"current": l.current, "default": l.default, "min": l.min, "max": l.max},
            "unit": UNIT, "unit_value": watts, "unit_state": state,
            "card": {"bus": c.bus, "index": c.index, "name": c.name, "cards": c.count},
        }))
    }

    fn check(&self, watts: u32) -> Result<(Card, Limits)> {
        let c = self.card()?;
        let l = self.limits(&c)?;
        if f64::from(watts) < l.min || f64::from(watts) > l.max {
            return Err(HelperError::invalid(format!(
                "{watts} W is outside the card's range {} to {} W", l.min, l.max
            )));
        }
        Ok((c, l))
    }

    /// Keep the value for the next start: `(kept, what was done)`.
    fn persist(&self, c: &Card, watts: u32) -> Result<(bool, String)> {
        let fail = |e: std::io::Error| HelperError::failed(format!("the limit is set, but {UNIT} was not written: {e}"));
        let file = self.cfg.path(UNIT);
        let systemctl = |words: &[&str]| match self.runner.run(Tool::Systemctl, words) {
            Ok(o) if o.ok => None,
            Ok(o) => Some(o.why()),
            Err(e) => Some(e),
        };
        match self.unit(c) {
            Unit::Foreign => Ok((false, format!(
                "{UNIT} does not set the limit of this card ({}): left alone, the limit lasts until the next restart", c.bus
            ))),
            Unit::Ours { line, text, .. } => {
                let dir = self.cfg.state_dir(INFO.state_dir);
                let first = dir.join(format!("{UNIT_NAME}.original"));
                if !first.exists() {
                    store::ensure_dir(&dir, 0o755).and_then(|()| store::write_atomic(&first, text.as_bytes(), 0o644)).map_err(fail)?;
                }
                let edited: Vec<String> = text
                    .lines()
                    .enumerate()
                    .map(|(i, l)| match exec_line(l) {
                        Some((_, _, head)) if i == line => format!("{head}{watts}"),
                        _ => l.to_string(),
                    })
                    .collect();
                store::write_atomic(&file, with_conditions(&edited.join("\n")).as_bytes(), 0o644).map_err(fail)?;
                systemctl(&["daemon-reload"]);
                Ok((true, format!("boot value in {UNIT} changed to {watts} W")))
            }
            Unit::Missing => {
                store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)
                    .and_then(|()| store::write_atomic(&file, new_unit(&c.bus, watts).as_bytes(), 0o644))
                    .map_err(fail)?;
                systemctl(&["daemon-reload"]);
                Ok(match systemctl(&["enable", UNIT_NAME]) {
                    None => (true, format!("{UNIT} created and enabled ({watts} W at boot)")),
                    Some(e) => (false, format!("{UNIT} written, but it could not be enabled: {e}")),
                })
            }
        }
    }

    fn set(&self, watts: u32) -> Result<Value> {
        // Asked again: the card may have changed while the password was typed.
        let (c, before) = self.check(watts)?;
        self.smi(&["-i", &c.bus, "-pl", &watts.to_string()])?;
        let (kept, detail) = self.persist(&c, watts)?;
        Ok(json!({
            "applied": watts, "previous": before.current, "persisted": kept, "unit": UNIT, "detail": detail,
            "card": c.bus,
        }))
    }
}

impl Service for Gpu {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            "GetInfo" => Prepared::new(Access::Open, json!({}), move |_| {
                self.info_json().map(|v| Reply::Text(v.to_string()))
            }),
            "SetPowerLimit" => {
                let (watts,): (u32,) = args(body)?;
                self.check(watts)?;
                Prepared::new(Access::Change(ACTION), json!({"watts": watts}), move |_| {
                    self.set(watts).map(|v| Reply::Text(v.to_string()))
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fail, ok, refusals, temp_root, Bench, MockRunner, TempRoot};

    /// Two cards; the second one drives the screen.
    fn two_cards(tag: &str) -> (TempRoot, Arc<MockRunner>) {
        let r = temp_root(tag);
        r.write("/sys/bus/pci/devices/0000:2b:00.0/boot_vga", "1\n");
        (r, tool("0, 00000000:0A:00.0, Card A\n1, 00000000:2B:00.0, Card B\n"))
    }

    fn tool(list: &'static str) -> Arc<MockRunner> {
        MockRunner::new(move |t, a| match (t, a) {
            (Tool::GpuSmi, [q, ..]) if q.starts_with("--query-gpu=index") => ok(list),
            (Tool::GpuSmi, ["-i", _, q, _]) if q.starts_with("--query-gpu=power") => ok("240.00, 285.00, 100.00, 320.00\n"),
            (Tool::GpuSmi, ["-i", _, "-pl", _]) | (Tool::Systemctl, _) => ok(""),
            other => fail(&format!("{other:?}")),
        })
    }

    fn bench(r: &TempRoot, run: &Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())))
    }

    #[test]
    fn the_limit_is_set_for_the_screen_card_and_kept() {
        let (r, run) = two_cards("gpu-new");
        let b = bench(&r, &run);
        assert_eq!(b.json("GetInfo", &())["card"], json!({"bus": "00000000:2B:00.0", "index": 1, "name": "Card B", "cards": 2}));
        let v = b.json("SetPowerLimit", &(200u32,));
        assert_eq!((&v["applied"], &v["previous"], &v["persisted"]), (&json!(200), &json!(240.0), &json!(true)));
        assert!(run.lines().contains(&"GpuSmi -i 00000000:2B:00.0 -pl 200".to_string()));
        assert!(run.lines().contains(&format!("Systemctl enable {UNIT_NAME}")));
        assert!(r.read(UNIT).contains("\nExecStart=/usr/bin/nvidia-smi -i 00000000:2B:00.0 -pl 200\n"));
        let i = b.json("GetInfo", &());
        assert_eq!((&i["unit_state"], &i["unit_value"]), (&json!("ours"), &json!(200.0)));
        // The next change edits only the number.
        b.json("SetPowerLimit", &(210u32,));
        assert_eq!(r.read(UNIT), new_unit("00000000:2B:00.0", 210));
        assert!(r.read("/var/lib/nfua-settings/gpu-power-limit.service.original").contains("-pl 200"));
    }

    #[test]
    fn a_unit_for_other_cards_is_left_alone() {
        for text in [
            "[Service]\nExecStart=/usr/bin/nvidia-smi -pl 200\n",
            "[Service]\nExecStart=/usr/bin/nvidia-smi -i 0 -pl 200\n",
            "[Service]\nExecStart=/bin/sh -c 'nvidia-smi -pl 200'\n",
            "[Service]\nExecStart=/usr/bin/nvidia-smi -i 1 -pl 200\nExecStart=/usr/bin/nvidia-smi -i 1 -pl 210\n",
        ] {
            let (r, run) = two_cards("gpu-foreign");
            r.write(UNIT, text);
            let v = bench(&r, &run).json("SetPowerLimit", &(150u32,));
            assert_eq!(v["persisted"], false, "{text}");
            assert_eq!(r.read(UNIT), text);
        }
        // With one card, a line without a card number is that card's.
        let r = temp_root("gpu-one");
        r.write(UNIT, "[Unit]\nDescription=x\n\n[Service]\nExecStart=/usr/bin/nvidia-smi  -pl 200.5\n");
        let v = bench(&r, &tool("0, 0000:01:00.0, Card\n")).json("SetPowerLimit", &(150u32,));
        assert_eq!(v["persisted"], true);
        assert_eq!(r.read(UNIT), format!(
            "[Unit]\nDescription=x\n{}\n\n[Service]\nExecStart=/usr/bin/nvidia-smi  -pl 150\n", CONDITIONS.join("\n")
        ));
    }

    #[test]
    fn values_outside_the_range_and_missing_cards_never_reach_the_prompt() {
        let (r, run) = two_cards("gpu-range");
        let b = bench(&r, &run);
        for w in [0u32, 99, 321, u32::MAX] {
            assert_eq!(b.error("SetPowerLimit", &(w,)), "Invalid", "{w}");
        }
        for list in ["", "0, --help, x\n"] {
            let b = bench(&r, &tool(list));
            assert_eq!(b.error("SetPowerLimit", &(200u32,)), "Failed");
            assert!(b.auth.asked.lock().unwrap().is_empty());
        }
        assert!(b.auth.asked.lock().unwrap().is_empty() && !run.lines().iter().any(|l| l.contains("-pl")));
        assert!(!r.path(UNIT).exists());
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let (r, run) = two_cards("gpu-deny");
            let b = Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetPowerLimit", &(200u32,)), kind);
            assert!(!run.lines().iter().any(|l| l.contains("-pl")) && !r.path(UNIT).exists());
        }
    }
}
