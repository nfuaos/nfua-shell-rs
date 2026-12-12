//! `io.github.nfuaos.HwSetup1`: the country of the wireless rules.
//!
//! The kernel's wireless core starts with the world rules until it knows the country. The country is
//! kept as a module option in one file of this helper and set at once with `iw`.

use super::{args, brief, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::runner::{Runner, Tool};
use crate::{safety, store, Config};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use zbus::message::Body;

const ACTION: &str = "io.github.nfuaos.hwsetup.regdomain";
const SERVICE_VERSION: &str = "1.1";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("SetRegdomain", &[("country", "s")], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "hwsetup",
    iface: "io.github.nfuaos.HwSetup1",
    path: "/io/github/nfuaos/HwSetup1",
    state_dir: "nfua-hwsetup",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

const OPTION_FILE: &str = "/etc/modprobe.d/nfua-regdom.conf";
/// The world rules: no country.
const WORLD: &str = "00";
const ZONES: &str = "/usr/share/zoneinfo";
/// These say where the computer is. `LANG` only says which language is read, so it counts last.
const REGIONAL: &[&str] = &[
    "LC_ALL", "LC_ADDRESS", "LC_TELEPHONE", "LC_MEASUREMENT", "LC_PAPER", "LC_MONETARY", "LC_NAME", "LC_TIME",
    "LC_NUMERIC",
];

fn is_code(s: &str) -> bool {
    s.len() == 2 && s.bytes().all(|b| b.is_ascii_uppercase())
}

fn word(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `uk_UA.UTF-8` gives `UA`; `C`, `en_150` and anything that is not a whole locale name give nothing.
fn territory(locale: &str) -> Option<&str> {
    let s = locale.trim();
    let (s, modifier) = s.split_once('@').map_or((s, None), |(a, b)| (a, Some(b)));
    let (s, codeset) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
    let (lang, country) = s.split_once('_')?;
    let ok = (2..=3).contains(&lang.len())
        && lang.bytes().all(|b| b.is_ascii_lowercase())
        && is_code(country)
        && codeset.is_none_or(word)
        && modifier.is_none_or(word);
    ok.then_some(country)
}

/// The country codes of the wireless regulatory database: magic, version, then entries of a code and
/// a pointer, ended by a zero pointer.
fn parse_regdb(data: &[u8]) -> BTreeSet<String> {
    if data.len() < 8 || &data[..4] != b"RGDB" {
        return BTreeSet::new();
    }
    data[8..]
        .as_chunks::<4>()
        .0
        .iter()
        .take_while(|e| e[2] != 0 || e[3] != 0)
        .filter_map(|e| std::str::from_utf8(&e[..2]).ok())
        .filter(|c| is_code(c))
        .map(str::to_string)
        .collect()
}

/// The country one `options cfg80211 ... ieee80211_regdom=XX` line sets.
fn option_of(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.len() < 3 || w[0] != "options" || w[1] != "cfg80211" {
            return None;
        }
        let v = w[2..].iter().rev().find_map(|x| x.strip_prefix("ieee80211_regdom="))?;
        let code = v.get(..2).filter(|c| c.bytes().all(|b| b.is_ascii_alphanumeric()))?;
        let ends = v[2..].bytes().next().is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_');
        ends.then(|| code.to_ascii_uppercase())
    })
}

fn option_text(code: &str) -> String {
    format!(
        "# NFUA OS hardware setup: the country of the wireless rules is {code}, chosen in Network Settings.\n\
         # The wireless core starts with the world rules (fewer channels, lower power) until it knows the\n\
         # country. Adapters that manage their own rules keep their own country. Remove this file for the\n\
         # world rules.\n\
         options cfg80211 ieee80211_regdom={code}\n"
    )
}

pub struct HwSetup {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

impl HwSetup {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read(self.cfg.path(path)).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// The codes that may be set, and where they come from. The regulatory database decides: a code it
    /// does not know would only give the world rules.
    fn countries(&self) -> (BTreeSet<String>, &'static str) {
        for p in ["/lib/firmware/regulatory.db", "/usr/lib/firmware/regulatory.db"] {
            let found = std::fs::read(self.cfg.path(p)).map(|d| parse_regdb(&d)).unwrap_or_default();
            if !found.is_empty() {
                return (found, "the wireless regulatory database");
            }
        }
        let table = self.read(&format!("{ZONES}/iso3166.tab")).unwrap_or_default();
        let found: BTreeSet<String> = table
            .lines()
            .filter_map(|l| l.split('\t').next())
            .filter(|c| is_code(c))
            .map(str::to_string)
            .collect();
        if found.is_empty() {
            (found, "nothing (no regulatory database and no time zone tables)")
        } else {
            (found, "the ISO 3166 table of the time zone files")
        }
    }

    /// What is set now, and in which file. The helper's own file comes first.
    fn configured(&self) -> Option<(String, String)> {
        if let Some(c) = self.read(OPTION_FILE).and_then(|t| option_of(&t)) {
            return Some((c, OPTION_FILE.into()));
        }
        safety::list(&self.cfg.path("/etc/modprobe.d")).iter().find_map(|p| {
            let name = p.file_name()?.to_str().filter(|n| n.ends_with(".conf"))?;
            let code = option_of(&std::fs::read_to_string(p).ok()?)?;
            Some((code, format!("/etc/modprobe.d/{name}")))
        })
    }

    fn time_zone(&self) -> Option<String> {
        let named = self.read("/etc/timezone").and_then(|t| Some(t.trim().lines().next()?.trim().to_string()));
        named.filter(|z| !z.is_empty()).or_else(|| {
            let link = std::fs::read_link(self.cfg.path("/etc/localtime")).ok()?;
            Some(link.to_str()?.split_once("zoneinfo/")?.1.to_string())
        })
    }

    /// The country of a time zone; an old zone name is followed to its current one.
    fn zone_country(&self, zone: &str) -> Option<String> {
        if ["Etc/", "UTC", "GMT"].iter().any(|p| zone.starts_with(p)) || ["Universal", "Zulu"].contains(&zone) {
            return None;
        }
        let mut names = vec![zone.to_string()];
        for l in self.read(&format!("{ZONES}/tzdata.zi")).unwrap_or_default().lines() {
            if let ["L", new, old] = l.split_whitespace().collect::<Vec<_>>()[..] {
                if old == zone {
                    names.push(new.into());
                }
            }
        }
        ["zone.tab", "zone1970.tab"].iter().find_map(|tab| {
            let text = self.read(&format!("{ZONES}/{tab}"))?;
            text.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                let code = f.first()?.split(',').next()?.trim();
                let hit = f.get(2).is_some_and(|z| names.iter().any(|n| n == z));
                (hit && is_code(code)).then(|| code.to_string())
            })
        })
    }

    /// A proposal for the country, and what it rests on.
    fn derived(&self, valid: &BTreeSet<String>) -> (Option<String>, String) {
        let text = self.read("/etc/default/locale").or_else(|| self.read("/etc/locale.conf")).unwrap_or_default();
        let vars: HashMap<&str, &str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim().trim_matches(['"', '\''])))
            .collect();
        let from = |key: &str| {
            let v = vars.get(key)?;
            Some((format!("locale {key}={v}"), territory(v)?.to_string()))
        };
        let mut tried: Vec<(String, String)> = REGIONAL.iter().find_map(|k| from(k)).into_iter().collect();
        if let Some(z) = self.time_zone() {
            tried.extend(self.zone_country(&z).map(|c| (format!("time zone {z}"), c)));
        }
        tried.extend(from("LANG"));
        match tried.iter().find(|(_, c)| valid.contains(c)) {
            Some((source, c)) => (Some(c.clone()), source.clone()),
            None => (None, "none: the world rules stay".into()),
        }
    }

    fn info_json(&self) -> Value {
        let (valid, from) = self.countries();
        let now = self.configured();
        let (country, source) = self.derived(&valid);
        json!({
            "version": SERVICE_VERSION,
            "configured": now.as_ref().map(|c| &c.0), "configured_in": now.as_ref().map(|c| &c.1),
            "derived": {"country": country, "source": source},
            "countries": valid, "countries_from": from,
            "iw": self.cfg.path(Tool::Iw.path()).is_file(), "file": OPTION_FILE,
        })
    }

    fn check(&self, raw: &str) -> Result<String> {
        let code = raw.trim().to_uppercase();
        if code == WORLD {
            return Ok(code);
        }
        if !is_code(&code) {
            return Err(HelperError::invalid(format!("{:?} is not a two-letter country code", brief(raw))));
        }
        if !self.countries().0.contains(&code) {
            return Err(HelperError::invalid(format!("{code} is not a country this computer's wireless rules know")));
        }
        Ok(code)
    }

    fn apply(&self, code: &str) -> Result<Value> {
        let previous = self.configured().map(|c| c.0);
        let file = self.cfg.path(OPTION_FILE);
        let written = if code == WORLD {
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)
                .and_then(|()| store::write_atomic(&file, option_text(code).as_bytes(), 0o644))
        };
        written.map_err(|e| HelperError::failed(format!("{OPTION_FILE} could not be changed: {e}")))?;
        let (now, detail) = match self.runner.run(Tool::Iw, &["reg", "set", code]) {
            Ok(o) if o.ok => (true, "applied now".to_string()),
            Ok(o) => (false, format!("kept for the next start; iw: {}", brief(o.why().lines().next().unwrap_or("")))),
            Err(e) => (false, format!("kept for the next start ({e})")),
        };
        Ok(json!({
            "applied": code, "previous": previous, "file": (code != WORLD).then_some(OPTION_FILE),
            "applied_now": now, "detail": detail,
        }))
    }
}

impl Service for HwSetup {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            "GetInfo" => Prepared::new(Access::Probe(None), json!({}), move |_| Ok(Reply::Text(self.info_json().to_string()))),
            "SetRegdomain" => {
                let (raw,): (String,) = args(body)?;
                let code = raw.trim().to_uppercase();
                if code != WORLD && !is_code(&code) {
                    return Err(HelperError::invalid(format!("{:?} is not a two-letter country code", brief(&raw))));
                }
                // The installed wireless rules are read only after polkit said yes.
                Prepared::new(Access::Change(ACTION), json!({"country": code}), move |_| {
                    let code = self.check(&code)?;
                    self.apply(&code).map(|v| Reply::Text(v.to_string()))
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

    fn root(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        std::fs::create_dir_all(r.path("/lib/firmware")).unwrap();
        std::fs::write(r.path("/lib/firmware/regulatory.db"), b"RGDB\0\0\0\x14DE\0\x08UA\0\x0900\0\x0a\0\0\0\0FR\0\x01").unwrap();
        r.write("/etc/default/locale", "LANG=en_FR.UTF-8\nLC_TIME=\"uk_UA.UTF-8\"\n");
        r.write("/etc/timezone", "Old/Town\n");
        r.write("/usr/share/zoneinfo/tzdata.zi", "L New/Town Old/Town\n");
        r.write("/usr/share/zoneinfo/zone.tab", "# x\nDE\t+1\tNew/Town\n");
        r
    }

    fn bench(r: &TempRoot, run: Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(HwSetup::new(r.config(), run)))
    }

    #[test]
    fn country_is_kept_applied_and_taken_away() {
        let r = root("hw-set");
        let run = MockRunner::new(|_, _| ok(""));
        let b = bench(&r, run.clone());
        let v = b.json("SetRegdomain", &("ua",));
        assert_eq!((&v["applied"], &v["previous"], &v["applied_now"]), (&json!("UA"), &Value::Null, &json!(true)));
        assert!(r.read(OPTION_FILE).ends_with("\noptions cfg80211 ieee80211_regdom=UA\n"));
        assert_eq!(b.auth.asked.lock().unwrap()[0], (ACTION.to_string(), true));
        let i = b.json("GetInfo", &());
        assert_eq!((&i["configured"], &i["configured_in"]), (&json!("UA"), &json!(OPTION_FILE)));
        assert_eq!(i["countries"], json!(["DE", "UA"]));
        let v = b.json("SetRegdomain", &("00",));
        assert_eq!((&v["previous"], &v["file"]), (&json!("UA"), &Value::Null));
        assert!(!r.path(OPTION_FILE).exists());
        assert_eq!(run.lines(), ["Iw reg set UA", "Iw reg set 00"]);
        // Without a working iw it is kept for the next start, and said so.
        let b = bench(&r, MockRunner::new(|_, _| fail("no such device")));
        assert_eq!(b.json("SetRegdomain", &("DE",))["applied_now"], false);
        assert!(r.path(OPTION_FILE).exists());
    }

    #[test]
    fn bad_codes_are_refused_before_the_prompt() {
        let r = root("hw-bad");
        let run = MockRunner::new(|_, _| ok(""));
        let b = bench(&r, run.clone());
        for no in ["", "U", "U A", "UA\noptions x", "../x", "01"] {
            assert_eq!(b.error("SetRegdomain", &(no,)), "Invalid", "{no:?}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
        // Codes this computer's rules do not know are refused after polkit (the installed tables
        // are never shown to a refused caller).
        for no in ["FR", "XX"] {
            assert_eq!(b.error("SetRegdomain", &(no,)), "Invalid", "{no:?}");
        }
        assert_eq!(b.auth.asked.lock().unwrap().len(), 2);
        assert!(run.lines().is_empty());
        // No table at all: nothing is valid.
        let r = temp_root("hw-none");
        assert_eq!(bench(&r, run).error("SetRegdomain", &("DE",)), "Invalid");
    }

    #[test]
    fn the_proposal_prefers_regional_settings_then_the_time_zone() {
        let r = root("hw-derive");
        let b = bench(&r, MockRunner::new(|_, _| ok("")));
        assert_eq!(b.json("GetInfo", &())["derived"]["country"], "UA");
        r.write("/etc/default/locale", "LANG=en_FR.UTF-8\n");
        assert_eq!(b.json("GetInfo", &())["derived"], json!({"country": "DE", "source": "time zone Old/Town"}));
        r.write("/etc/timezone", "Etc/UTC\n");
        assert_eq!(b.json("GetInfo", &())["derived"]["country"], Value::Null);
        for no in ["C", "en_150", "uk_UA.UTF-8 x", "uk_UA.", "UA", "uk_UA@"] {
            assert_eq!(territory(no), None, "{no}");
        }
        assert_eq!(option_of("# options cfg80211 ieee80211_regdom=DE\n options  cfg80211 a=1 ieee80211_regdom=ua\n").unwrap(), "UA");
        assert_eq!(option_of("options cfg80211 ieee80211_regdom=UAX"), None);
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let r = root("hw-deny");
            let run = MockRunner::new(|_, _| ok(""));
            let b = Bench::with(&r.config(), Arc::new(HwSetup::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetRegdomain", &("DE",)), kind);
            assert!(run.lines().is_empty() && !r.path(OPTION_FILE).exists());
        }
    }
}
