//! `io.github.nfuaos.SysProp1`: boot menu, system environment variables, computer name, kexec,
//! CPU security mitigations.
//!
//! Every change: compare the client's `base` hash, back up, write atomically, run `update-grub`
//! where needed, check the result, and put the old files back when anything went wrong.

use super::{alias, args, method, not_supported, Access, Info, Method, Options, Prepared, Reply, Service};
use crate::error::{HelperError, Kind, Result};
use crate::hash::{sha256_file, sha256_hex};
use crate::runner::{Runner, Tool};
use crate::store::{self, Change};
use crate::{read_optional, safety, Config};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use zbus::message::Body;
use zbus::zvariant::OwnedValue;

const READ: &str = "io.github.nfuaos.sysprop.read";
const ENV: &str = "io.github.nfuaos.sysprop.system-env";
const ENV_RISKY: &str = "io.github.nfuaos.sysprop.system-env-risky";
const BOOT: &str = "io.github.nfuaos.sysprop.boot";
const HOST: &str = "io.github.nfuaos.sysprop.hostname";
const TIDY: &str = "io.github.nfuaos.sysprop.hostname-tidy";
const RESTORE: &str = "io.github.nfuaos.sysprop.restore";
const PROBE: &str = "io.github.nfuaos.sysprop.probe";
const MITIGATIONS: &str = "io.github.nfuaos.sysprop.mitigations";

/// Interface version the clients compare (1.1 and up has the os-prober switch).
const SERVICE_VERSION: &str = "1.2";

pub static INFO: Info = Info {
    key: "sysprop",
    iface: "io.github.nfuaos.SysProp1",
    path: "/io/github/nfuaos/SysProp1",
    state_dir: "nfua-sysprop",
    methods: METHODS,
    signals: super::CHANGED,
    properties: &[],
};

type Sig = &'static [(&'static str, &'static str)];
const REQUEST: Sig = &[("request", "a{sv}")];
const RESULT: Sig = &[("result", "s")];
const SET_ENV: Sig = &[("set", "a{ss}"), ("remove", "as"), ("confirmed", "as"), ("base", "s")];
const NAME_BASE: Sig = &[("name", "s"), ("base", "s")];

const METHODS: &[Method] = &[
    method("GetBootEntries", &[], &[("state", "s")]),
    method("PreviewBootSettings", REQUEST, &[("diff", "s")]),
    method("SetBootSettings", REQUEST, RESULT),
    method("SetSystemEnvironment", SET_ENV, &[("backup", "s")]),
    method("SetComputerName", NAME_BASE, RESULT),
    method("TidyHosts", &[], &[("changed", "b")]),
    method("ProbeOtherSystems", &[], &[("found", "s")]),
    method("ListBackups", &[], &[("backups", "s")]),
    method("RestoreBackup", &[("kind", "s"), ("name", "s")], &[("backup", "s")]),
    method("GetMitigations", &[], &[("state", "s")]),
    method("SetMitigations", &[("enabled", "b"), ("base", "s")], RESULT),
    // Additions of this helper.
    method("SetKexecDisabled", &[("disabled", "b")], RESULT),
    alias("SetHostname", "SetComputerName", NAME_BASE, RESULT),
    alias("SetGrub", "SetBootSettings", REQUEST, RESULT),
    alias("SetSystemEnv", "SetSystemEnvironment", SET_ENV, &[("backup", "s")]),
];

const GRUB: &str = "/etc/default/grub";
const GRUB_D: &str = "/etc/default/grub.d";
const GRUB_CFG: &str = "/boot/grub/grub.cfg";
const ENVIRONMENT: &str = "/etc/environment";
const HOSTNAME: &str = "/etc/hostname";
const HOSTS: &str = "/etc/hosts";
const KEXEC_CONF: &str = "/etc/sysctl.d/60-nfua-kexec.conf";
const KEXEC_KEY: &str = "kernel.kexec_load_disabled";

/// The one file that switches the mitigations off: it adds to the kernel parameters of the other
/// files instead of editing them, so switching them on again is removing it.
const MITIGATIONS_CFG: &str = "/etc/default/grub.d/60-nfua-mitigations.cfg";
const MITIGATIONS_TEXT: &str = "# Managed by NFUA System Properties (CPU Security Mitigations)\n\
    GRUB_CMDLINE_LINUX_DEFAULT=\"${GRUB_CMDLINE_LINUX_DEFAULT} mitigations=off\"\n";
const MITIGATIONS_BACKUPS: &str = "/var/backups/nfua-sysprop";
const CPU_VULNERABILITIES: &str = "/sys/devices/system/cpu/vulnerabilities";
const KEEP_MITIGATIONS_BACKUPS: usize = 20;

/// Backup kind and the files it covers.
const KINDS: &[(&str, &[&str])] =
    &[("environment", &[ENVIRONMENT]), ("grub", &[GRUB]), ("hostname", &[HOSTNAME, HOSTS])];

pub struct SysProp {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

// ---------------------------------------------------------------------------------------------
// Text formats
// ---------------------------------------------------------------------------------------------

/// First shell word of a value: quotes and a trailing comment removed.
fn shell_value(v: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut it = v.trim().chars();
    while let Some(c) = it.next() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None | Some('"'), '\\') => out.extend(it.next()),
            (None, c) if c.is_whitespace() => break,
            (_, c) => out.push(c),
        }
    }
    out
}

/// `KEY` of a `GRUB_KEY=value` line.
fn grub_key(line: &str) -> Option<&str> {
    let (k, _) = line.trim_start().split_once('=')?;
    let ok = k.starts_with("GRUB_")
        && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    ok.then_some(k)
}

fn grub_values(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| Some((grub_key(l)?.to_string(), shell_value(l.split_once('=')?.1))))
        .collect()
}

/// Set keys: the last line of a key is replaced, earlier ones go, a new key is added at the end.
fn edit_grub(text: &str, set: &BTreeMap<String, String>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let last: HashMap<&str, usize> =
        lines.iter().enumerate().filter_map(|(i, l)| Some((grub_key(l)?, i))).collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        match grub_key(l).and_then(|k| Some((k, set.get(k)?))) {
            Some((k, v)) if last[k] == i => out.push(format!("{k}=\"{v}\"")),
            Some(_) => {}
            None => out.push(l.to_string()),
        }
    }
    for (k, v) in set.iter().filter(|(k, _)| !last.contains_key(k.as_str())) {
        out.push(format!("{k}=\"{v}\""));
    }
    out.join("\n") + "\n"
}

/// Words of a `menuentry` / `submenu` line.
fn menu_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quote, mut any) = (None, false);
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None | Some('"'), '\\') => {
                cur.extend(it.next());
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (_, c) => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

#[derive(Debug)]
struct Entry {
    title: String,
    id: String,
    path: String,
    value: String,
    os: bool,
}

/// Entries of `grub.cfg` with the value `GRUB_DEFAULT` needs to select each one.
fn parse_grub_cfg(text: &str) -> Vec<Entry> {
    enum Block {
        Submenu(String, String),
        Other,
    }
    let mut out: Vec<Entry> = Vec::new();
    let mut stack: Vec<Block> = Vec::new();
    let mut top = 0;
    for raw in text.lines() {
        let s = raw.trim();
        if s == "}" {
            stack.pop();
            continue;
        }
        if s.starts_with('#') || !s.ends_with('{') {
            continue;
        }
        let words = menu_words(&s[..s.len() - 1]);
        let kind = words.first().map(String::as_str).unwrap_or("");
        let inside = stack.iter().any(|b| matches!(b, Block::Other));
        if inside || !matches!(kind, "menuentry" | "submenu") {
            stack.push(Block::Other);
            continue;
        }
        let title = words.get(1).cloned().unwrap_or_default();
        let after = |names: &[&str]| {
            words.iter().zip(words.iter().skip(1)).find(|(k, _)| names.contains(&k.as_str())).map(|(_, v)| v.clone())
        };
        let id = after(&["$menuentry_id_option", "--id"]).unwrap_or_default();
        let is_top = stack.is_empty();
        if kind == "submenu" {
            stack.push(Block::Submenu(title, id));
        } else {
            let parents: Vec<(&str, &str)> = stack
                .iter()
                .filter_map(|b| match b {
                    Block::Submenu(t, i) => Some((t.as_str(), i.as_str())),
                    Block::Other => None,
                })
                .collect();
            let pick = |t: &str, i: &str| if i.is_empty() { t.to_string() } else { i.to_string() };
            let mut path: Vec<&str> = parents.iter().map(|p| p.0).collect();
            path.push(&title);
            let mut value: Vec<String> = parents.iter().map(|(t, i)| pick(t, i)).collect();
            value.push(pick(&title, &id));
            let memtest = words.iter().zip(words.iter().skip(1)).any(|(k, v)| k == "--class" && v == "memtest");
            out.push(Entry {
                path: path.join(" > "),
                value: if is_top && top == 0 { "0".into() } else { value.join(">") },
                os: id != "uefi-firmware" && !memtest && title != "UEFI Firmware Settings" && !title.starts_with("Memory test"),
                title,
                id,
            });
            stack.push(Block::Other);
        }
        if is_top {
            top += 1;
        }
    }
    out
}

/// The last `mitigations=` word of a kernel command line; without one the kernel protects itself.
fn mitigations_word(cmdline: &str) -> Option<&str> {
    cmdline.split_whitespace().rfind(|w| w.starts_with("mitigations="))
}

fn mitigations_on(cmdline: &str) -> bool {
    mitigations_word(cmdline).is_none_or(|w| !w.eq_ignore_ascii_case("mitigations=off"))
}

/// Replace `$GRUB_X` and `${GRUB_X}`, as the shell that reads these files does.
fn expand_grub(value: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(i) = rest.find("$") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let braced = tail.starts_with('{');
        let name = &tail[usize::from(braced)..];
        let len = name.bytes().take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_').count();
        let closed = !braced || name[len..].starts_with('}');
        if name.starts_with("GRUB_") && closed {
            out.push_str(vars.get(&name[..len]).map(String::as_str).unwrap_or(""));
            rest = &name[len + usize::from(braced)..];
        } else {
            out.push('$');
            rest = tail;
        }
    }
    out + rest
}

/// What the first normal entry of a boot menu says about the mitigations.
fn menu_mitigations_on(cfg: &str) -> Option<bool> {
    cfg.lines()
        .map(str::trim)
        .filter(|l| matches!(l.split_whitespace().next(), Some("linux" | "linuxefi" | "linux16")))
        .find(|l| !(l.contains("recovery") && l.contains("single")))
        .map(mitigations_on)
}

/// What is at a path: nothing, a file with its bytes, or a link with its target.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Nothing,
    File(Vec<u8>),
    Link(PathBuf),
}

/// Name of a `NAME=value` line of `/etc/environment`.
fn env_key(line: &str) -> Option<&str> {
    let l = line.trim_start();
    let l = l.strip_prefix("export ").map(str::trim_start).unwrap_or(l);
    let k = l.split_once('=')?.0.trim_end();
    safety::check_env_name(k).is_ok().then_some(k)
}

fn edit_environment(text: &str, set: &BTreeMap<String, String>, remove: &[String]) -> String {
    let mut left = set.clone();
    let mut out = Vec::new();
    for l in text.lines() {
        match env_key(l) {
            Some(k) if remove.iter().any(|r| r == k) => {}
            // The first line of a variable is replaced, later ones would win over it: gone.
            Some(k) if set.contains_key(k) => {
                out.extend(left.remove(k).map(|v| format!("{k}=\"{v}\"")));
            }
            _ => out.push(l.to_string()),
        }
    }
    out.extend(left.iter().map(|(k, v)| format!("{k}=\"{v}\"")));
    if out.is_empty() { String::new() } else { out.join("\n") + "\n" }
}

/// Rewrite the `127.0.1.1` line; `names` in order, other names of the line are kept unless dropped.
fn edit_hosts(text: &str, names: &[&str], drop: &[&str]) -> String {
    let mut out = Vec::new();
    let mut done = false;
    for l in text.lines() {
        let (body, comment) = match l.find('#') {
            Some(i) => (&l[..i], Some(&l[i..])),
            None => (l, None),
        };
        let mut words = body.split_whitespace();
        if done || words.next() != Some("127.0.1.1") {
            out.push(l.to_string());
            continue;
        }
        done = true;
        let mut all: Vec<&str> = names.to_vec();
        all.extend(words.filter(|w| !names.contains(w) && !drop.contains(w)));
        let tail = comment.map(|c| format!(" {c}")).unwrap_or_default();
        out.push(format!("127.0.1.1\t{}{tail}", all.join(" ")));
    }
    if !done {
        let at = out.iter().position(|l| l.trim_start().starts_with("127.0.0.1")).map(|i| i + 1).unwrap_or(0);
        out.insert(at, format!("127.0.1.1\t{}", names.join(" ")));
    }
    out.join("\n") + "\n"
}

/// The changed lines, `-` old and `+` new (both files differ only in single lines).
fn line_diff(file: &str, old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let minus = a.iter().filter(|l| !b.contains(l)).map(|l| format!("-{l}\n"));
    let plus = b.iter().filter(|l| !a.contains(l)).map(|l| format!("+{l}\n"));
    let body: String = minus.chain(plus).collect();
    if body.is_empty() { String::new() } else { format!("--- {file}\n+++ {file}\n{body}") }
}

// ---------------------------------------------------------------------------------------------

impl SysProp {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn state_dir(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir)
    }

    fn read(&self, path: &str) -> Result<String> {
        read_optional(&self.cfg.path(path))
            .map(Option::unwrap_or_default)
            .map_err(|e| HelperError::failed(format!("{path}: {e}")))
    }

    fn check_base(&self, got: &str, now: &str) -> Result<()> {
        if got == now {
            Ok(())
        } else {
            Err(HelperError::new(
                Kind::Changed,
                "the settings were changed by something else in the meantime: open the window again",
            ))
        }
    }

    fn grub_d(&self) -> Vec<PathBuf> {
        safety::list(&self.cfg.path(GRUB_D))
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "cfg"))
            .collect()
    }

    fn boot_base(&self) -> String {
        let mut all = sha256_file(&self.cfg.path(GRUB));
        for f in self.grub_d() {
            all.push_str(&f.to_string_lossy());
            all.push_str(&sha256_file(&f));
        }
        sha256_hex(all.as_bytes())
    }

    /// Effective values, and the keys a `grub.d` file sets over `/etc/default/grub`.
    fn grub_effective(&self) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
        let mut vals = grub_values(&self.read(GRUB)?);
        let mut over = BTreeMap::new();
        for f in self.grub_d() {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
            for (k, v) in grub_values(&std::fs::read_to_string(&f).unwrap_or_default()) {
                if safety::GRUB_KEYS.contains(&k.as_str()) {
                    over.insert(k.clone(), name.clone());
                }
                vals.insert(k, v);
            }
        }
        Ok((vals, over))
    }

    fn boot_state(&self) -> Result<Value> {
        let (vals, over) = self.grub_effective()?;
        let cfg = self.read(GRUB_CFG)?;
        let entries = parse_grub_cfg(&cfg);
        let def = vals.get("GRUB_DEFAULT").cloned().unwrap_or_else(|| "0".into());
        let current = entries.iter().find(|e| e.value == def || e.id == def || e.title == def || e.path == def.replace('>', " > "));
        let other: Vec<&str> =
            entries.iter().filter(|e| e.id.starts_with("osprober-")).map(|e| e.path.as_str()).collect();
        let osp_on = match vals.get("GRUB_DISABLE_OS_PROBER").map(String::as_str) {
            Some("true") => false,
            Some("false") => true,
            _ => !other.is_empty(),
        };
        let shown: BTreeMap<&str, &String> =
            safety::GRUB_KEYS.iter().filter_map(|k| Some((*k, vals.get(*k)?))).collect();
        Ok(json!({
            "service": SERVICE_VERSION,
            "base": self.boot_base(),
            "values": shown,
            "default_entry": current.map(|e| e.value.clone()).unwrap_or(def),
            "entries": entries.iter().map(|e| json!({
                "title": e.title, "id": e.id, "path": e.path, "value": e.value, "os": e.os,
            })).collect::<Vec<_>>(),
            // The boot loader shows its list for 10 seconds when another system is in it.
            "menu_forced": !other.is_empty(),
            "forced_timeout": 10,
            "os_prober": {
                "on": osp_on,
                "installed": self.cfg.path(Tool::OsProber.path()).exists(),
                "in_menu": other,
            },
            "overrides": over,
        }))
    }

    /// Request options to `GRUB_*` values. The default entry must exist in the current menu.
    fn boot_request(&self, o: &mut Options) -> Result<BTreeMap<String, String>> {
        let mut set = BTreeMap::new();
        let mut put = |k: &str, v: String| -> Result<()> {
            safety::check_grub(k, &v)?;
            set.insert(k.to_string(), v);
            Ok(())
        };
        let seconds = |v: Option<i64>, what: &str| match v {
            Some(n) if !(0..=999).contains(&n) => {
                Err(HelperError::invalid(format!("{what} must be 0 to 999 seconds")))
            }
            v => Ok(v),
        };
        if let Some(d) = o.text("default")? {
            let known = parse_grub_cfg(&self.read(GRUB_CFG)?).iter().any(|e| e.value == d);
            if !known {
                return Err(HelperError::invalid("this boot entry does not exist"));
            }
            put("GRUB_DEFAULT", d)?;
        }
        if let Some(menu) = o.flag("menu")? {
            put("GRUB_TIMEOUT_STYLE", if menu { "menu" } else { "hidden" }.into())?;
        }
        if let Some(n) = seconds(o.number("timeout")?, "the time to show the list")? {
            put("GRUB_TIMEOUT", n.to_string())?;
        }
        if let Some(n) = seconds(o.number("recordfail_timeout")?, "the time after a failed start")? {
            put("GRUB_RECORDFAIL_TIMEOUT", n.to_string())?;
        }
        if let Some(on) = o.flag("os_prober")? {
            put("GRUB_DISABLE_OS_PROBER", (!on).to_string())?;
        }
        if set.is_empty() {
            return Err(HelperError::invalid("no boot setting was given"));
        }
        Ok(set)
    }

    fn check_overrides(&self, set: &BTreeMap<String, String>) -> Result<()> {
        let (_, over) = self.grub_effective()?;
        match set.keys().find_map(|k| over.get_key_value(k)) {
            None => Ok(()),
            Some((k, f)) => Err(HelperError::failed(format!(
                "{k} is set in {GRUB_D}/{f}, which wins over {GRUB}: the change would have no effect"
            ))),
        }
    }

    /// Run `update-grub` and look at what it made.
    fn rebuild_boot_menu(&self) -> std::result::Result<(), String> {
        let out = self.runner.run(Tool::UpdateGrub, &[])?;
        if !out.ok {
            return Err(format!("update-grub failed: {}", out.why()));
        }
        match self.read(GRUB_CFG) {
            Ok(t) if parse_grub_cfg(&t).iter().any(|e| e.os) => Ok(()),
            Ok(_) => Err("update-grub made a boot menu without any system in it".into()),
            Err(e) => Err(e.message),
        }
    }

    /// Back up, write, rebuild the boot menu when asked; everything comes back on a problem.
    fn change(&self, kind: &str, changes: &[Change], rebuild: bool) -> Result<String> {
        let pairs: Vec<(Change, Option<store::FileMeta>)> = changes.iter().cloned().map(|c| (c, None)).collect();
        self.change_with_meta(kind, &pairs, rebuild)
    }

    fn change_with_meta(
        &self,
        kind: &str,
        changes: &[(Change, Option<store::FileMeta>)],
        rebuild: bool,
    ) -> Result<String> {
        let files = KINDS.iter().find(|k| k.0 == kind).map(|k| k.1).unwrap_or(&[]);
        let files: Vec<PathBuf> = files.iter().map(|f| self.cfg.path(f)).collect();
        let name = store::backup(&self.state_dir(), kind, &files)?;
        let cfg_path = self.cfg.path(GRUB_CFG);
        let old_cfg = if rebuild {
            let old = read_optional(&cfg_path)
                .map_err(|e| HelperError::failed(format!("{GRUB_CFG}: {e}")))?;
            Some(old.ok_or_else(|| HelperError::failed(format!("{GRUB_CFG} is missing")))?)
        } else {
            None
        };
        let applied = store::apply_with_meta(changes)?;
        let Some(old_cfg) = old_cfg else { return Ok(name) };
        if let Err(why) = self.rebuild_boot_menu() {
            let mut back = store::undo(&applied, why);
            // The menu that worked before is put back as it was, byte for byte.
            let same = std::fs::read(&cfg_path).is_ok_and(|b| b == old_cfg.as_bytes());
            if !same {
                if let Err(e) = store::write_atomic(&cfg_path, old_cfg.as_bytes(), 0o600) {
                    back.message.push_str(&format!(" The old boot menu could not be put back: {e}"));
                }
            }
            return Err(back);
        }
        Ok(name)
    }

    fn set_boot(&self, set: &BTreeMap<String, String>, base: &str) -> Result<Value> {
        self.check_base(base, &self.boot_base())?;
        self.check_overrides(set)?;
        let old = self.read(GRUB)?;
        let new = edit_grub(&old, set);
        if grub_values(&old) == grub_values(&new) {
            return Ok(json!({"changed": false, "backup": "", "base": self.boot_base()}));
        }
        let name = self.change("grub", &[Change::write(self.cfg.path(GRUB), new)], true)?;
        Ok(json!({"changed": true, "backup": name, "base": self.boot_base()}))
    }

    fn set_environment(
        &self,
        set: &BTreeMap<String, String>,
        remove: &[String],
        base: &str,
    ) -> Result<String> {
        self.check_base(base, &sha256_file(&self.cfg.path(ENVIRONMENT)))?;
        let new = edit_environment(&self.read(ENVIRONMENT)?, set, remove);
        self.change("environment", &[Change::write(self.cfg.path(ENVIRONMENT), new)], false)
    }

    fn name_base(&self) -> String {
        let h = |p: &str| sha256_file(&self.cfg.path(p));
        sha256_hex(format!("{}{}", h(HOSTNAME), h(HOSTS)).as_bytes())
    }

    /// `/etc/hostname` without comments.
    fn static_name(&self) -> Result<String> {
        let t = self.read(HOSTNAME)?;
        Ok(t.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).unwrap_or("").into())
    }

    fn set_name(&self, name: &str, base: &str) -> Result<Value> {
        self.check_base(base, &self.name_base())?;
        let old = self.static_name()?;
        if old == name {
            return Ok(json!({"changed": false, "name": name, "old": old, "backup": ""}));
        }
        // Accumulate all pending hostname aliases across repeated renames before reboot so
        // TidyHosts removes every intermediate name, not just the most recent one.
        let journal_path = self.state_dir().join("hostname.json");
        let prev_journal: Value = std::fs::read(&journal_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut pending: Vec<String> = Vec::new();
        let mut push_alias = |s: &str| {
            if !s.is_empty() && s != name && safety::check_hostname(s).is_ok() && !pending.iter().any(|x| x == s) {
                pending.push(s.to_string());
            }
        };
        if let Some(arr) = prev_journal["pending"].as_array() {
            for item in arr.iter().filter_map(Value::as_str) {
                push_alias(item);
            }
        }
        if let Some(prev_old) = prev_journal["old"].as_str() {
            push_alias(prev_old);
        }
        push_alias(&old);
        if let Ok(running) = self.read("/proc/sys/kernel/hostname") {
            push_alias(running.trim());
        }
        // The running name stays resolvable until the restart; TidyHosts removes all pending aliases later.
        let mut names: Vec<&str> = vec![name];
        for p in &pending {
            names.push(p.as_str());
        }
        let hosts = edit_hosts(&self.read(HOSTS)?, &names, &[]);
        store::ensure_dir(&self.state_dir(), 0o755)
            .map_err(|e| HelperError::failed(e.to_string()))?;
        let journal = json!({"old": old, "pending": pending, "new": name, "time": store::unix_now()}).to_string();
        let backup = self.change(
            "hostname",
            &[
                Change::write(self.cfg.path(HOSTS), hosts),
                Change::write(journal_path, journal),
                Change::write(self.cfg.path(HOSTNAME), format!("{name}\n")),
            ],
            false,
        )?;
        Ok(json!({"changed": true, "name": name, "old": old, "backup": backup, "restart": true}))
    }

    fn tidy_hosts(&self) -> Result<bool> {
        let journal = self.state_dir().join("hostname.json");
        let v: Value = std::fs::read(&journal)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let name = self.static_name()?;
        let running = self.read("/proc/sys/kernel/hostname")?;
        if running.trim() != name {
            return Ok(false);
        }
        let mut stale: Vec<String> = Vec::new();
        let mut add_stale = |s: &str| {
            if !s.is_empty() && s != name && !stale.iter().any(|x| x == s) {
                stale.push(s.to_string());
            }
        };
        if let Some(arr) = v["pending"].as_array() {
            for item in arr.iter().filter_map(Value::as_str) {
                add_stale(item);
            }
        }
        if let Some(old) = v["old"].as_str() {
            add_stale(old);
        }
        if stale.is_empty() {
            return Ok(false);
        }
        let hosts = self.read(HOSTS)?;
        let remove_refs: Vec<&str> = stale.iter().map(String::as_str).collect();
        let new = edit_hosts(&hosts, &[&name], &remove_refs);
        if new == hosts {
            return Ok(false);
        }
        self.change(
            "hostname",
            &[Change::write(self.cfg.path(HOSTS), new), Change { path: journal, content: None }],
            false,
        )?;
        Ok(true)
    }

    fn restore_backup(&self, kind: &str, files: &[&str], name: &str) -> Result<String> {
        let dir = self.state_dir().join("backups").join(kind).join(name);
        let real = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
        if !real {
            return Err(HelperError::invalid("this backup does not exist"));
        }
        let mut changes = Vec::new();
        for f in files {
            let fname = f.rsplit('/').next().unwrap_or(f);
            let from = dir.join(fname);
            // A file that did not exist then is left alone rather than deleted.
            if let Some(t) = read_optional(&from).map_err(|e| HelperError::failed(e.to_string()))? {
                let meta = store::read_backup_meta(&dir, fname);
                changes.push((Change::write(self.cfg.path(f), t), meta));
            }
        }
        if changes.is_empty() {
            return Err(HelperError::failed("this backup is empty"));
        }
        self.change_with_meta(kind, &changes, kind == "grub")
    }

    fn probe(&self) -> Result<Value> {
        let out = self.runner.run(Tool::OsProber, &[]).map_err(HelperError::failed)?;
        if !out.ok {
            return Err(HelperError::failed(format!("os-prober: {}", out.why())));
        }
        // DEVICE:LONG NAME:SHORT:TYPE
        let rows = out.stdout.lines().filter_map(|l| {
            let mut f = l.split(':');
            let (device, name) = (f.next()?, f.next()?);
            let short = f.next().unwrap_or("");
            Some(json!({"device": device, "name": if name.is_empty() { short } else { name }}))
        });
        Ok(Value::Array(rows.collect()))
    }

    /// What the managed file is now, without following a link.
    fn mitigations_held(&self) -> Result<Held> {
        let file = self.cfg.path(MITIGATIONS_CFG);
        let fail = |e: std::io::Error| HelperError::failed(format!("{MITIGATIONS_CFG}: {e}"));
        match std::fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Held::Nothing),
            Err(e) => Err(fail(e)),
            Ok(m) if m.file_type().is_symlink() => std::fs::read_link(&file).map(Held::Link).map_err(fail),
            Ok(m) if m.is_file() => std::fs::read(&file).map(Held::File).map_err(fail),
            Ok(_) => Err(HelperError::invalid(format!("{MITIGATIONS_CFG} is not a regular file"))),
        }
    }

    /// Kernel parameters of the next start, and the files after which they had the mitigations off.
    fn next_cmdline(&self, with_ours: bool) -> Result<(String, Vec<String>)> {
        let ours = self.cfg.path(MITIGATIONS_CFG);
        let mut files = vec![self.cfg.path(GRUB)];
        files.extend(self.grub_d().into_iter().filter(|f| with_ours || *f != ours));
        let mut vars = BTreeMap::new();
        let mut off = Vec::new();
        const KEYS: [&str; 2] = ["GRUB_CMDLINE_LINUX", "GRUB_CMDLINE_LINUX_DEFAULT"];
        for f in files {
            let text = read_optional(&f).map_err(|e| HelperError::failed(format!("{}: {e}", f.display())))?;
            for l in text.unwrap_or_default().lines() {
                let Some(k) = grub_key(l) else { continue };
                let v = expand_grub(&shell_value(l.split_once('=').map_or("", |x| x.1)), &vars);
                let name = f.to_string_lossy().into_owned();
                if KEYS.contains(&k) && !mitigations_on(&v) && !off.contains(&name) {
                    off.push(name);
                }
                vars.insert(k.to_string(), v);
            }
        }
        Ok((KEYS.iter().filter_map(|k| vars.get(*k)).cloned().collect::<Vec<_>>().join(" "), off))
    }

    /// `base` of the mitigations: which managed file the client saw.
    fn mitigations_base(held: &Held) -> String {
        match held {
            Held::Nothing => "absent".into(),
            Held::Link(_) => "symlink".into(),
            Held::File(b) => sha256_hex(b),
        }
    }

    fn mitigations_state(&self) -> Result<Value> {
        let cmdline = self.read("/proc/cmdline")?.trim().to_string();
        let now = mitigations_on(&cmdline);
        let held = self.mitigations_held()?;
        let next = mitigations_on(&self.next_cmdline(true)?.0);
        let (others, off) = self.next_cmdline(false)?;
        let mut count = BTreeMap::from(
            ["total", "mitigated", "vulnerable", "not_affected", "unknown"].map(|k| (k, 0)),
        );
        let mut rows = Vec::new();
        for f in safety::list(&self.cfg.path(CPU_VULNERABILITIES)) {
            let Ok(t) = std::fs::read_to_string(&f) else { continue };
            let low = t.trim().to_lowercase();
            let state = if low.starts_with("vulnerable") {
                "vulnerable"
            } else if low.starts_with("not affected") {
                "not_affected"
            } else if low.starts_with("mitigation:") {
                "mitigated"
            } else {
                "unknown"
            };
            for k in ["total", state] {
                *count.entry(k).or_default() += 1;
            }
            let name = f.file_name().unwrap_or_default().to_string_lossy();
            rows.push(json!({"name": name, "status": t.trim(), "state": state}));
        }
        let label = |on| if on { "On \u{2014} Safe Default" } else { "Off \u{2014} Max Performance" };
        let ours_off = matches!(&held, Held::File(b) if String::from_utf8_lossy(b)
            .lines()
            .any(|l| grub_key(l).is_some_and(|k| k.starts_with("GRUB_CMDLINE_LINUX"))
                && !mitigations_on(&shell_value(l.split_once('=').map_or("", |x| x.1)))));
        Ok(json!({
            "service": SERVICE_VERSION,
            "current_boot": now, "current_label": label(now),
            "cmdline": cmdline, "cmdline_token": mitigations_word(&cmdline),
            "next_boot": next, "next_label": label(next),
            "pending_reboot": now != next,
            "managed_file": self.cfg.path(MITIGATIONS_CFG),
            "managed_exists": matches!(held, Held::File(_)),
            "managed_is_link": matches!(held, Held::Link(_)),
            "managed_off": ours_off,
            "external_off": if mitigations_on(&others) { Vec::new() } else { off },
            "vulnerabilities": rows, "summary": count,
            "base": Self::mitigations_base(&held),
        }))
    }

    /// Put the managed file into a given state in one step.
    fn put_mitigations(&self, to: &Held) -> std::io::Result<()> {
        let file = self.cfg.path(MITIGATIONS_CFG);
        let remove = || match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        match to {
            Held::Nothing => remove(),
            Held::Link(target) => remove().and_then(|()| std::os::unix::fs::symlink(target, &file)),
            Held::File(b) => {
                store::ensure_dir(&self.cfg.path(GRUB_D), 0o755)?;
                store::write_atomic(&file, b, 0o644)
            }
        }
    }

    /// Root's own copy of the managed file and the boot menu, with a note of what it was for.
    fn backup_mitigations(&self, held: &Held, menu: &[u8], enabled: bool) -> Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        let fail = |e: std::io::Error| HelperError::failed(format!("the backup could not be made: {e}"));
        let top = self.cfg.path(MITIGATIONS_BACKUPS);
        store::ensure_dir(&top, 0o700).map_err(fail)?;
        let base = format!("mitigations-{}", store::local_stamp(store::unix_now()));
        let mut n = 1;
        let dir = loop {
            let d = top.join(if n == 1 { base.clone() } else { format!("{base}-{n}") });
            match std::fs::DirBuilder::new().mode(0o700).create(&d) {
                Ok(()) => break d,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 999 => n += 1,
                Err(e) => return Err(fail(e)),
            }
        };
        let note = json!({
            "time": store::unix_now(), "target": self.cfg.path(MITIGATIONS_CFG),
            "existed": matches!(held, Held::File(_)), "enabled": enabled,
        });
        let name = MITIGATIONS_CFG.rsplit('/').next().unwrap_or("");
        store::write_atomic(&dir.join("manifest.json"), note.to_string().as_bytes(), 0o600).map_err(fail)?;
        store::write_atomic(&dir.join("grub.cfg"), menu, 0o600).map_err(fail)?;
        if let Held::File(b) = held {
            store::write_atomic(&dir.join(name), b, 0o600).map_err(fail)?;
        }
        let mut all: Vec<PathBuf> = safety::list(&top);
        all.retain(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("mitigations-"))
                && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
        });
        while all.len() > KEEP_MITIGATIONS_BACKUPS {
            let _ = std::fs::remove_dir_all(all.remove(0));
        }
        Ok(dir)
    }

    fn set_mitigations(&self, enabled: bool, base: &str) -> Result<Value> {
        let held = self.mitigations_held()?;
        if matches!(held, Held::Link(_)) && !enabled {
            return Err(HelperError::invalid(format!("{MITIGATIONS_CFG} must not be a link")));
        }
        self.check_base(base, &Self::mitigations_base(&held))?;
        let want = if enabled { Held::Nothing } else { Held::File(MITIGATIONS_TEXT.into()) };
        if held == want {
            let state = self.mitigations_state()?;
            return Ok(json!({"changed": false, "backup": null, "output": "", "state": state}));
        }
        let menu_file = self.cfg.path(GRUB_CFG);
        let menu = std::fs::read(&menu_file).map_err(|e| HelperError::failed(format!("{GRUB_CFG}: {e}")))?;
        let backup = self.backup_mitigations(&held, &menu, enabled)?;
        let changed = self
            .put_mitigations(&want)
            .map_err(|e| format!("{MITIGATIONS_CFG} was not changed: {e}"))
            .and_then(|()| self.rebuild_boot_menu())
            .and_then(|()| {
                // The menu must really say what the files say now (another file may still win).
                let expected = mitigations_on(&self.next_cmdline(true).map_err(|e| e.message)?.0);
                match menu_mitigations_on(&self.read(GRUB_CFG).map_err(|e| e.message)?) {
                    Some(on) if on != expected => {
                        Err("update-grub did not put the setting into the boot menu".to_string())
                    }
                    _ => Ok(()),
                }
            });
        if let Err(why) = changed {
            let mut bad = Vec::new();
            bad.extend(self.put_mitigations(&held).err().map(|e| format!("{MITIGATIONS_CFG}: {e}")));
            if std::fs::read(&menu_file).ok().as_ref() != Some(&menu) {
                bad.extend(store::write_atomic(&menu_file, &menu, 0o600).err().map(|e| format!("{GRUB_CFG}: {e}")));
            }
            let end = if bad.is_empty() {
                "Nothing was changed (the old file and boot menu are back).".to_string()
            } else {
                format!("Putting the old state back also failed: {}", bad.join("; "))
            };
            return Err(HelperError::failed(format!("{why}. {end} Backup: {}", backup.display())));
        }
        Ok(json!({"changed": true, "backup": backup, "output": "", "state": self.mitigations_state()?}))
    }

    /// Files under `/etc/default/grub` and `/etc/default/grub.d/*.cfg` whose kernel cmdline
    /// effectively sets `sysctl.kernel.kexec_load_disabled=1`.
    fn kexec_locked_by_bootloader(&self) -> Result<Vec<String>> {
        let mut files = vec![self.cfg.path(GRUB)];
        files.extend(self.grub_d());
        let mut vars = BTreeMap::new();
        let mut locked_files = Vec::new();
        const KEYS: [&str; 2] = ["GRUB_CMDLINE_LINUX", "GRUB_CMDLINE_LINUX_DEFAULT"];
        for f in files {
            let text = read_optional(&f)
                .map_err(|e| HelperError::failed(format!("{}: {e}", f.display())))?;
            for l in text.unwrap_or_default().lines() {
                let Some(k) = grub_key(l) else { continue };
                let v = expand_grub(&shell_value(l.split_once('=').map_or("", |x| x.1)), &vars);
                vars.insert(k.to_string(), v);
                if KEYS.contains(&k) {
                    let combined = KEYS
                        .iter()
                        .filter_map(|kk| vars.get(*kk))
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let last = combined
                        .split_whitespace()
                        .filter_map(|w| w.strip_prefix("sysctl.kernel.kexec_load_disabled="))
                        .next_back();
                    if last == Some("1") {
                        let name = f.to_string_lossy().into_owned();
                        if !locked_files.contains(&name) {
                            locked_files.push(name);
                        }
                    } else if last == Some("0") {
                        locked_files.clear();
                    }
                }
            }
        }
        Ok(locked_files)
    }

    fn set_kexec(&self, disabled: bool) -> Result<Value> {
        safety::check_sysctl_key(KEXEC_KEY)?;
        if !disabled {
            let locked_grub = self.kexec_locked_by_bootloader()?;
            if !locked_grub.is_empty() {
                return Err(HelperError::blocked(format!(
                    "kexec cannot be re-enabled because sysctl.kernel.kexec_load_disabled=1 is set in the boot loader configuration ({})",
                    locked_grub.join(", ")
                )));
            }
            let cmdline = read_optional(&self.cfg.path("/proc/cmdline"))
                .unwrap_or(None)
                .unwrap_or_default();
            let cmdline_locked = cmdline
                .split_whitespace()
                .filter_map(|w| w.strip_prefix("sysctl.kernel.kexec_load_disabled="))
                .next_back()
                == Some("1");
            if cmdline_locked && !self.cfg.path(GRUB).exists() && self.grub_d().is_empty() {
                return Err(HelperError::blocked(
                    "kexec cannot be re-enabled because this kernel booted with sysctl.kernel.kexec_load_disabled=1 and no GRUB configuration was found to override it",
                ));
            }
        }
        let fail = |e: std::io::Error| HelperError::failed(e.to_string());
        let conf = self.cfg.path(KEXEC_CONF);
        let content = disabled.then(|| format!("{KEXEC_KEY} = 1\n").into_bytes());
        if disabled {
            store::ensure_dir(&self.cfg.path("/etc/sysctl.d"), 0o755).map_err(fail)?;
        }
        let applied = store::apply(&[Change { path: conf, content }])?;
        let live = self.cfg.path("/proc/sys/kernel/kexec_load_disabled");
        // The kernel only lets this go from 0 to 1; going back needs a restart.
        if disabled {
            if let Err(e) = store::write_attr(&live, "1\n") {
                return Err(store::undo(&applied, format!("the kernel did not take the setting: {e}")));
            }
        }
        let now = std::fs::read_to_string(&live).unwrap_or_default().trim() == "1";
        Ok(json!({"disabled": disabled, "active_now": now, "restart": now != disabled}))
    }
}

fn text(v: Value) -> Reply {
    Reply::Text(v.to_string())
}

impl Service for SysProp {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            "GetBootEntries" => {
                Prepared::new(Access::Read(READ), json!({}), move |_| self.boot_state().map(text))
            }
            "PreviewBootSettings" => {
                let (raw,): (HashMap<String, OwnedValue>,) = args(body)?;
                Prepared::new(Access::Read(READ), json!({}), move |_| {
                    let mut o = Options::new(raw);
                    let _ = o.text("base")?;
                    let set = self.boot_request(&mut o)?;
                    o.finish()?;
                    self.check_overrides(&set)?;
                    let old = self.read(GRUB)?;
                    Ok(Reply::Text(line_diff(GRUB, &old, &edit_grub(&old, &set))))
                })
            }
            "SetBootSettings" => {
                let (raw,): (HashMap<String, OwnedValue>,) = args(body)?;
                let mut o = Options::new(raw);
                let base = o.text("base")?.unwrap_or_default();
                let set = self.boot_request(&mut o)?;
                o.finish()?;
                Prepared::new(Access::Change(BOOT), json!(set), move |_| {
                    self.set_boot(&set, &base).map(text)
                })
            }
            "SetSystemEnvironment" => {
                type Env = (HashMap<String, String>, Vec<String>, Vec<String>, String);
                let (set, remove, confirmed, base): Env = args(body)?;
                let set: BTreeMap<String, String> = set.into_iter().collect();
                if set.len() + remove.len() == 0 || set.len() + remove.len() > 200 {
                    return Err(HelperError::invalid("1 to 200 variables can be changed at once"));
                }
                let mut risky = false;
                let all = set
                    .iter()
                    .map(|(k, v)| (k, Some(v.as_str())))
                    .chain(remove.iter().map(|k| (k, None)));
                for (k, v) in all {
                    safety::check_env_name(k)?;
                    if let Some(v) = v {
                        safety::check_env_value(k, v)?;
                        if remove.contains(k) {
                            return Err(HelperError::invalid(format!("{k} is both set and removed")));
                        }
                    }
                    if let Some(why) = safety::env_risk(k, v) {
                        if !confirmed.contains(k) {
                            return Err(HelperError::new(
                                Kind::NeedsConfirmation,
                                format!("{k} needs a confirmation: {why}"),
                            ));
                        }
                    }
                    risky |= !safety::env_is_plain(k);
                }
                let log = json!({"set": set.keys().collect::<Vec<_>>(), "remove": remove, "confirmed": confirmed});
                let action = if risky { ENV_RISKY } else { ENV };
                Prepared::new(Access::Change(action), log, move |_| {
                    self.set_environment(&set, &remove, &base).map(Reply::Text)
                })
            }
            "SetComputerName" => {
                let (name, base): (String, String) = args(body)?;
                safety::check_hostname(&name)?;
                Prepared::new(Access::Change(HOST), json!({"name": name}), move |_| {
                    self.set_name(&name, &base).map(text)
                })
            }
            "TidyHosts" => Prepared::new(Access::Change(TIDY), json!({}), move |_| {
                self.tidy_hosts().map(Reply::Bool)
            }),
            "ProbeOtherSystems" => Prepared::new(Access::Change(PROBE), json!({}), move |_| {
                self.probe().map(text)
            }),
            "ListBackups" => Prepared::new(Access::Read(READ), json!({}), move |_| {
                let v: BTreeMap<&str, Vec<String>> = KINDS
                    .iter()
                    .map(|(k, _)| (*k, store::list_backups(&self.state_dir(), k)))
                    .collect();
                Ok(text(json!(v)))
            }),
            "RestoreBackup" => {
                let (kind, name): (String, String) = args(body)?;
                safety::check_backup_name(&name)?;
                let (kind, files) = *KINDS
                    .iter()
                    .find(|k| k.0 == kind)
                    .ok_or_else(|| HelperError::invalid("unknown kind of backup"))?;
                Prepared::new(Access::Change(RESTORE), json!({"kind": kind, "name": name}), move |_| {
                    self.restore_backup(kind, files, &name).map(Reply::Text)
                })
            }
            "GetMitigations" => Prepared::new(Access::Read(READ), json!({}), move |_| {
                self.mitigations_state().map(text)
            }),
            "SetMitigations" => {
                let (enabled, base): (bool, String) = args(body)?;
                if base.is_empty() {
                    return Err(HelperError::invalid("base is missing"));
                }
                Prepared::new(Access::Change(MITIGATIONS), json!({"enabled": enabled}), move |_| {
                    self.set_mitigations(enabled, &base).map(text)
                })
            }
            "SetKexecDisabled" => {
                let (disabled,): (bool,) = args(body)?;
                Prepared::new(Access::Change(BOOT), json!({"disabled": disabled}), move |_| {
                    self.set_kexec(disabled).map(text)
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
    use crate::testing::{fail, ok, snapshot, temp_root, Bench, MockRunner, OpenGate, TempRoot};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use zbus::zvariant::Value as ZValue;

    const CFG: &str = "function x {\n}\nmenuentry 'NFUA OS' --class linux $menuentry_id_option 'simple-1' {\n\tif x ; then\n\tfi\n}\nsubmenu 'Advanced' $menuentry_id_option 'adv' {\n\tmenuentry 'Recovery' $menuentry_id_option 'rec' {\n\t}\n}\nmenuentry 'Other' --class other $menuentry_id_option 'osprober-x' {\n}\nmenuentry 'UEFI Firmware Settings' $menuentry_id_option 'uefi-firmware' {\n}\n";
    const DEFAULT: &str = "# keep me\nGRUB_DEFAULT=0\nGRUB_TIMEOUT=5 # secs\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n";

    type Req = HashMap<&'static str, ZValue<'static>>;

    fn root(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write(GRUB, DEFAULT);
        r.write(GRUB_CFG, CFG);
        r.write(ENVIRONMENT, "# c\nPATH=\"/usr/bin:/bin\"\nLANG=C\nLANG=D\n");
        r.write(HOSTNAME, "old-pc\n");
        r.write(HOSTS, "127.0.0.1 localhost\n127.0.1.1 old-pc extra # mine\n::1 localhost\n");
        r.write("/proc/sys/kernel/hostname", "old-pc\n");
        r
    }

    fn bench(r: &TempRoot, run: Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(SysProp::new(r.config(), run)))
    }

    fn quiet() -> Arc<MockRunner> {
        MockRunner::new(|_, _| ok(""))
    }

    fn boot_base(b: &Bench) -> String {
        let v: Value = serde_json::from_str(&b.text("GetBootEntries", &())).unwrap();
        v["base"].as_str().unwrap().to_string()
    }

    #[test]
    fn boot_state_has_what_the_client_reads() {
        let r = root("sp-state");
        let b = bench(&r, quiet());
        let v: Value = serde_json::from_str(&b.text("GetBootEntries", &())).unwrap();
        let values: Vec<&str> =
            v["entries"].as_array().unwrap().iter().map(|e| e["value"].as_str().unwrap()).collect();
        assert_eq!(values, ["0", "adv>rec", "osprober-x", "uefi-firmware"]);
        assert_eq!(v["entries"][1]["path"], "Advanced > Recovery");
        assert_eq!(v["entries"][3]["os"], false);
        assert_eq!(v["default_entry"], "0");
        assert_eq!(v["values"]["GRUB_TIMEOUT"], "5");
        assert_eq!(v["os_prober"], json!({"on": true, "installed": false, "in_menu": ["Other"]}));
        assert_eq!(b.auth.asked.lock().unwrap()[0], (READ.to_string(), false));
    }

    #[test]
    fn boot_settings_are_written_atomically() {
        let r = root("sp-boot");
        let run = quiet();
        let b = bench(&r, run.clone());
        let base = boot_base(&b);
        let req = Req::from([
            ("default", "adv>rec".into()), ("menu", false.into()), ("timeout", 0i32.into()),
            ("os_prober", false.into()), ("base", base.clone().into()),
        ]);
        let mut preview = req.clone();
        preview.remove("base");
        assert!(b.text("PreviewBootSettings", &(preview,)).contains("+GRUB_DEFAULT=\"adv>rec\""));
        assert_eq!(r.read(GRUB), DEFAULT);
        let v: Value = serde_json::from_str(&b.text("SetGrub", &(req.clone(),))).unwrap();
        assert_eq!(v["changed"], true);
        let new = r.read(GRUB);
        assert!(new.starts_with("# keep me\nGRUB_DEFAULT=\"adv>rec\"\nGRUB_TIMEOUT=\"0\"\n"), "{new}");
        assert!(new.contains("GRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n"));
        assert!(new.contains("GRUB_DISABLE_OS_PROBER=\"true\"\n"));
        assert_eq!(run.lines(), ["UpdateGrub "]);
        let bk = v["backup"].as_str().unwrap();
        assert_eq!(r.read(&format!("/var/lib/nfua-sysprop/backups/grub/{bk}/grub")), DEFAULT);
        // No temporary file is left, and the same base does not work twice.
        assert_eq!(std::fs::read_dir(r.path("/etc/default")).unwrap().count(), 1);
        assert_eq!(b.error("SetBootSettings", &(req,)), "Changed");
        // Back to the old settings.
        b.text("RestoreBackup", &("grub", bk));
        assert_eq!(r.read(GRUB), DEFAULT);
    }

    #[test]
    fn failed_update_grub_brings_everything_back() {
        for mode in ["fail", "empty", "nostart"] {
            let r = root("sp-roll");
            let cfg = r.path(GRUB_CFG);
            let run = MockRunner::new(move |_, _| match mode {
                "fail" => {
                    std::fs::write(&cfg, "half a menu").unwrap();
                    fail("no space")
                }
                "empty" => {
                    std::fs::write(&cfg, "").unwrap();
                    ok("")
                }
                _ => Err("not there".into()),
            });
            let b = bench(&r, run);
            let req = Req::from([("timeout", 9i32.into()), ("base", boot_base(&b).into())]);
            let before = (snapshot(&r.path("/etc")), snapshot(&r.path("/boot")));
            assert_eq!(b.error("SetBootSettings", &(req,)), "Failed", "{mode}");
            assert_eq!(before, (snapshot(&r.path("/etc")), snapshot(&r.path("/boot"))), "{mode}");
            assert!(r.read("/var/lib/nfua-sysprop/changes.log").contains("\"event\":\"failed\""));
        }
    }

    #[test]
    fn bad_boot_requests() {
        let r = root("sp-badboot");
        let run = quiet();
        let b = bench(&r, run.clone());
        let bad: Vec<Req> = vec![
            Req::new(),
            Req::from([("default", "$(reboot)".into())]),
            Req::from([("default", "not-there".into())]),
            Req::from([("timeout", (-1i32).into())]),
            Req::from([("timeout", "5".into())]),
            Req::from([("timeout", 1000i32.into())]),
            Req::from([("menu", 1i32.into())]),
            Req::from([("GRUB_CMDLINE_LINUX", "x".into())]),
        ];
        for q in bad {
            assert_eq!(b.error("SetBootSettings", &(q.clone(),)), "Invalid", "{q:?}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty());
        // A drop-in file would win: say so instead of pretending.
        r.write("/etc/default/grub.d/50-x.cfg", "GRUB_TIMEOUT=1\n");
        let q = Req::from([("timeout", 3i32.into()), ("base", boot_base(&b).into())]);
        assert_eq!(b.error("SetBootSettings", &(q,)), "Failed");
        assert_eq!(r.read(GRUB), DEFAULT);
        assert!(run.lines().is_empty());
    }

    fn env(r: &TempRoot, b: &Bench, set: &[(&str, &str)], rm: &[&str], conf: &[&str]) -> std::result::Result<(), String> {
        let set: HashMap<&str, &str> = set.iter().copied().collect();
        let base = sha256_file(&r.path(ENVIRONMENT));
        b.call("SetSystemEnvironment", &(set, rm.to_vec(), conf.to_vec(), base))
            .map(drop)
            .map_err(|e| e.name().rsplit('.').next().unwrap().to_string())
    }

    #[test]
    fn environment_edits_keep_the_rest() {
        let r = root("sp-env");
        std::fs::set_permissions(r.path(ENVIRONMENT), std::fs::Permissions::from_mode(0o640)).unwrap();
        let b = bench(&r, quiet());
        env(&r, &b, &[("LANG", "en_US.UTF-8"), ("TZ", "UTC")], &[], &[]).unwrap();
        assert_eq!(
            r.read(ENVIRONMENT),
            "# c\nPATH=\"/usr/bin:/bin\"\nLANG=\"en_US.UTF-8\"\nTZ=\"UTC\"\n"
        );
        assert_eq!(std::fs::metadata(r.path(ENVIRONMENT)).unwrap().permissions().mode() & 0o777, 0o640);
        env(&r, &b, &[("MY_VAR", "secret-value")], &["LANG"], &[]).unwrap();
        assert!(!r.read(ENVIRONMENT).contains("LANG"));
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert_eq!(asked, [ENV, ENV_RISKY]);
        // Names are logged, values never.
        let log = r.read("/var/lib/nfua-sysprop/changes.log");
        assert!(log.contains("MY_VAR") && !log.contains("secret-value"));
    }

    #[test]
    fn risky_variables_need_their_confirmation() {
        let r = root("sp-risk");
        let b = bench(&r, quiet());
        let before = r.read(ENVIRONMENT);
        for (k, v) in [
            ("LD_PRELOAD", "/x.so"),
            ("PATH", "/opt:/usr/bin:/bin"),
            ("DISPLAY", "x"),
            ("EDITOR", "/tmp/evil"),
            ("VISUAL", "/tmp/evil"),
            ("PAGER", "/tmp/evil"),
            ("JAVA_HOME", "/tmp/evil"),
        ] {
            assert_eq!(env(&r, &b, &[(k, v)], &[], &["OTHER"]), Err("NeedsConfirmation".into()), "{k}");
        }
        assert_eq!(env(&r, &b, &[], &["PATH"], &[]), Err("NeedsConfirmation".into()));
        assert_eq!(env(&r, &b, &[("A", "x\nB=1")], &[], &[]), Err("Invalid".into()));
        assert_eq!(env(&r, &b, &[("A", "1")], &["A"], &[]), Err("Invalid".into()));
        assert_eq!(env(&r, &b, &[], &[], &[]), Err("Invalid".into()));
        let none: HashMap<&str, &str> = HashMap::from([("A", "1")]);
        assert_eq!(b.error("SetSystemEnv", &(none, Vec::<&str>::new(), Vec::<&str>::new(), "stale")), "Changed");
        assert_eq!(r.read(ENVIRONMENT), before);
        // Full control: with the confirmation it is done.
        env(&r, &b, &[("LD_PRELOAD", "/x.so")], &[], &["LD_PRELOAD"]).unwrap();
        assert!(r.read(ENVIRONMENT).contains("LD_PRELOAD=\"/x.so\""));
    }

    #[test]
    fn root_files_that_are_links_are_not_followed() {
        let r = root("sp-link");
        r.write("/victim", "keep");
        std::fs::remove_file(r.path(ENVIRONMENT)).unwrap();
        r.link(ENVIRONMENT, r.path("/victim").to_str().unwrap());
        let b = bench(&r, quiet());
        assert_eq!(env(&r, &b, &[("LANG", "C")], &[], &[]), Err("Failed".into()));
        assert_eq!(r.read("/victim"), "keep");
    }

    #[test]
    fn computer_name_and_tidy() {
        let r = root("sp-name");
        let b = bench(&r, quiet());
        let base = |r: &TempRoot| {
            let h = |p: &str| sha256_file(&r.path(p));
            sha256_hex(format!("{}{}", h(HOSTNAME), h(HOSTS)).as_bytes())
        };
        assert_eq!(b.error("SetComputerName", &("bad name", base(&r))), "Invalid");
        assert_eq!(b.error("SetComputerName", &("new-pc", "stale")), "Changed");
        let v: Value = serde_json::from_str(&b.text("SetHostname", &("new-pc", base(&r)))).unwrap();
        assert_eq!((&v["changed"], &v["old"]), (&json!(true), &json!("old-pc")));
        assert_eq!(r.read(HOSTNAME), "new-pc\n");
        assert!(r.read(HOSTS).contains("127.0.1.1\tnew-pc old-pc extra # mine\n"));
        assert!(r.read("/var/lib/nfua-sysprop/hostname.json").contains("\"old\":\"old-pc\""));
        // Before the restart the running name must stay.
        assert_eq!(b.call("TidyHosts", &()).unwrap().reply, Reply::Bool(false));
        r.write("/proc/sys/kernel/hostname", "new-pc\n");
        assert_eq!(b.call("TidyHosts", &()).unwrap().reply, Reply::Bool(true));
        assert!(r.read(HOSTS).contains("127.0.1.1\tnew-pc extra # mine\n"));
        assert_eq!(b.call("TidyHosts", &()).unwrap().reply, Reply::Bool(false));
    }

    #[test]
    fn half_written_name_change_is_rolled_back() {
        let r = root("sp-half");
        // The last file of the change cannot be written: it is a folder.
        std::fs::remove_file(r.path(HOSTNAME)).unwrap();
        r.link(HOSTNAME, "/nonexistent/name");
        let b = bench(&r, quiet());
        let hosts = r.read(HOSTS);
        let base = sha256_hex(sha256_file(&r.path(HOSTS)).as_bytes());
        assert_eq!(b.error("SetComputerName", &("new-pc", base)), "Failed");
        assert_eq!(r.read(HOSTS), hosts);
        assert!(!r.path("/var/lib/nfua-sysprop/hostname.json").exists());
    }

    #[test]
    fn backups_cannot_be_used_to_leave_the_folder() {
        let r = root("sp-trav");
        let b = bench(&r, quiet());
        for (kind, name) in [("environment", "../../../etc"), ("../x", "1"), ("environment", "..")] {
            assert_eq!(b.error("RestoreBackup", &(kind, name)), "Invalid");
        }
        assert_eq!(b.error("RestoreBackup", &("environment", "12345")), "Invalid");
        assert!(b.text("ListBackups", &()).contains("\"environment\":[]"));
    }

    #[test]
    fn kexec_switch() {
        let r = root("sp-kexec");
        let b = bench(&r, quiet());
        // Without the kernel setting the file is taken back.
        assert_eq!(b.error("SetKexecDisabled", &(true,)), "Failed");
        assert!(!r.path(KEXEC_CONF).exists());
        r.write("/proc/sys/kernel/kexec_load_disabled", "0\n");
        let v: Value = serde_json::from_str(&b.text("SetKexecDisabled", &(true,))).unwrap();
        assert_eq!(v, json!({"disabled": true, "active_now": true, "restart": false}));
        assert_eq!(r.read(KEXEC_CONF), "kernel.kexec_load_disabled = 1\n");
        let v: Value = serde_json::from_str(&b.text("SetKexecDisabled", &(false,))).unwrap();
        assert_eq!(v["restart"], true);
        assert!(!r.path(KEXEC_CONF).exists());

        // When GRUB drop-in hardcodes sysctl.kernel.kexec_load_disabled=1, unlocking is refused
        // instead of silently pretending it unlocked.
        r.write(
            "/etc/default/grub.d/50-nfua.cfg",
            "GRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT sysctl.kernel.kexec_load_disabled=1\"\n",
        );
        let v: Value = serde_json::from_str(&b.text("SetKexecDisabled", &(true,))).unwrap();
        assert_eq!(v["disabled"], true);
        assert_eq!(b.error("SetKexecDisabled", &(false,)), "Blocked");
        assert!(r.path(KEXEC_CONF).exists());
    }

    #[test]
    fn other_systems_are_listed() {
        let r = root("sp-probe");
        let b = bench(&r, MockRunner::new(|t, _| {
            assert_eq!(t, Tool::OsProber);
            ok("/dev/sdb1:Other System (loader):Other:chain\n/dev/sdc2::Short:linux\n")
        }));
        let v: Value = serde_json::from_str(&b.text("ProbeOtherSystems", &())).unwrap();
        assert_eq!(v[0], json!({"device": "/dev/sdb1", "name": "Other System (loader)"}));
        assert_eq!(v[1]["name"], "Short");
    }

    #[test]
    fn refused_callers_change_nothing() {
        for answer in [Ok(Verdict::Denied), Ok(Verdict::Dismissed), Err("gone".to_string())] {
            let r = root("sp-deny");
            r.write("/proc/sys/kernel/kexec_load_disabled", "0\n");
            let before = snapshot(&r.path("/etc"));
            let run = quiet();
            let svc = Arc::new(SysProp::new(r.config(), run.clone()));
            let b = Bench::with(&r.config(), svc, answer, Arc::new(OpenGate));
            assert!(env(&r, &b, &[("LANG", "C")], &[], &[]).is_err());
            assert!(b.call("SetComputerName", &("new-pc", "x")).is_err());
            assert!(b.call("SetBootSettings", &(Req::from([("timeout", 1i32.into())]),)).is_err());
            assert!(b.call("SetKexecDisabled", &(true,)).is_err());
            assert!(b.call("GetBootEntries", &()).is_err());
            assert_eq!(before, snapshot(&r.path("/etc")));
            assert_eq!(r.read("/proc/sys/kernel/kexec_load_disabled"), "0\n");
            assert!(run.lines().is_empty());
        }
    }

    const LINUX: &str = "menuentry 'NFUA OS' --class linux $menuentry_id_option 'simple-1' {\n\tlinux /vmlinuz root=x @\n}\n";

    /// update-grub stand-in: writes a menu with the parameters the files give.
    fn grub(r: &TempRoot) -> Arc<MockRunner> {
        let svc = SysProp::new(r.config(), quiet());
        let menu = r.path(GRUB_CFG);
        MockRunner::new(move |_, _| {
            std::fs::write(&menu, LINUX.replace('@', &svc.next_cmdline(true).unwrap().0)).unwrap();
            ok("")
        })
    }

    #[test]
    fn mitigations_switch_off_and_on() {
        let r = root("sp-mit");
        r.write(GRUB_CFG, &LINUX.replace('@', "quiet splash"));
        r.write("/proc/cmdline", "root=x quiet\n");
        r.write(&format!("{CPU_VULNERABILITIES}/a"), "Mitigation: x\n");
        r.write(&format!("{CPU_VULNERABILITIES}/b"), "Not affected\n");
        let before = (r.read(GRUB), r.read(GRUB_CFG));
        let run = grub(&r);
        let b = bench(&r, run.clone());
        let v = b.json("GetMitigations", &());
        assert_eq!((&v["current_boot"], &v["next_boot"], &v["base"]), (&json!(true), &json!(true), &json!("absent")));
        assert_eq!(v["summary"], json!({"total": 2, "mitigated": 1, "vulnerable": 0, "not_affected": 1, "unknown": 0}));
        assert_eq!(b.error("SetMitigations", &(false, "stale")), "Changed");
        assert_eq!(b.error("SetMitigations", &(false, "")), "Invalid");
        let v = b.json("SetMitigations", &(false, "absent"));
        assert_eq!((&v["changed"], &v["state"]["next_boot"], &v["state"]["pending_reboot"]), (&json!(true), &json!(false), &json!(true)));
        assert_eq!(r.read(MITIGATIONS_CFG), MITIGATIONS_TEXT);
        assert!(r.read(GRUB_CFG).contains("quiet splash mitigations=off"));
        assert_eq!(std::fs::metadata(r.path(MITIGATIONS_BACKUPS)).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_to_string(Path::new(v["backup"].as_str().unwrap()).join("grub.cfg")).unwrap(), before.1);
        // Asking for what is already there changes nothing.
        let base = v["state"]["base"].as_str().unwrap().to_string();
        assert_eq!(b.json("SetMitigations", &(false, &base))["changed"], false);
        assert_eq!(b.json("SetMitigations", &(true, &base))["state"]["next_boot"], true);
        assert!(!r.path(MITIGATIONS_CFG).exists());
        assert_eq!((r.read(GRUB), r.read(GRUB_CFG)), before);
        assert_eq!(run.lines(), ["UpdateGrub ", "UpdateGrub "]);
        let asked = b.auth.asked.lock().unwrap();
        assert!(asked.contains(&(READ.to_string(), false)) && asked.contains(&(MITIGATIONS.to_string(), true)));
    }

    #[test]
    fn failed_mitigation_changes_are_rolled_back() {
        for mode in ["fail", "empty", "ignored", "nostart"] {
            let r = root("sp-mitroll");
            r.write(GRUB_CFG, &LINUX.replace('@', "quiet"));
            let menu = r.path(GRUB_CFG);
            let run = MockRunner::new(move |_, _| match mode {
                "fail" => {
                    std::fs::write(&menu, "half").unwrap();
                    fail("no space")
                }
                "empty" => {
                    std::fs::write(&menu, "").unwrap();
                    ok("")
                }
                // It ran, but the menu does not have the setting.
                "ignored" => ok(""),
                _ => Err("not there".into()),
            });
            let b = bench(&r, run);
            let before = (snapshot(&r.path("/etc")), snapshot(&r.path("/boot")));
            assert_eq!(b.error("SetMitigations", &(false, "absent")), "Failed", "{mode}");
            assert_eq!(before, (snapshot(&r.path("/etc")), snapshot(&r.path("/boot"))), "{mode}");
        }
    }

    #[test]
    fn mitigation_links_and_other_files() {
        let r = root("sp-mitlink");
        r.write(GRUB_CFG, &LINUX.replace('@', ""));
        r.write("/victim", "keep");
        r.link(MITIGATIONS_CFG, r.path("/victim").to_str().unwrap());
        let b = bench(&r, grub(&r));
        assert_eq!(b.json("GetMitigations", &())["managed_is_link"], true);
        // Never written through; switching on removes the link itself, and a failure puts it back.
        assert_eq!(b.error("SetMitigations", &(false, "symlink")), "Invalid");
        let failing = bench(&r, MockRunner::new(|_, _| fail("no")));
        assert_eq!(failing.error("SetMitigations", &(true, "symlink")), "Failed");
        assert_eq!(std::fs::read_link(r.path(MITIGATIONS_CFG)).unwrap(), r.path("/victim"));
        b.json("SetMitigations", &(true, "symlink"));
        assert_eq!(r.read("/victim"), "keep");
        assert!(std::fs::symlink_metadata(r.path(MITIGATIONS_CFG)).is_err());
        // Another file has them off: said plainly, and not touched.
        r.write("/etc/default/grub.d/10-x.cfg", "GRUB_CMDLINE_LINUX=\"$GRUB_CMDLINE_LINUX mitigations=off\"\n");
        let v = b.json("GetMitigations", &());
        assert_eq!((&v["next_boot"], v["external_off"].as_array().unwrap().len()), (&json!(false), 1));
        assert!(!mitigations_on("a mitigations=auto mitigations=off") && mitigations_on("mitigations=off mitigations=auto"));
    }

    #[test]
    fn refused_callers_keep_the_mitigations() {
        for answer in [Ok(Verdict::Denied), Ok(Verdict::Dismissed), Err("gone".to_string())] {
            let r = root("sp-mitdeny");
            let run = quiet();
            let svc = Arc::new(SysProp::new(r.config(), run.clone()));
            let b = Bench::with(&r.config(), svc, answer, Arc::new(OpenGate));
            assert!(b.call("SetMitigations", &(false, "absent")).is_err());
            assert!(b.call("GetMitigations", &()).is_err());
            assert!(!r.path(MITIGATIONS_CFG).exists() && run.lines().is_empty());
        }
    }

    #[test]
    fn repeated_hostname_changes_track_all_pending_aliases_and_backup_restore_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("sp-multi-host");
        let b = bench(&r, quiet());
        // Rename alpha -> beta -> gamma before reboot.
        let base1 = SysProp::new(r.config(), quiet()).name_base();
        b.json("SetComputerName", &("beta", base1.as_str()));
        let base2 = SysProp::new(r.config(), quiet()).name_base();
        b.json("SetComputerName", &("gamma", base2.as_str()));
        let hosts_mid = r.read(HOSTS);
        assert!(hosts_mid.contains("gamma") && hosts_mid.contains("beta") && hosts_mid.contains("old-pc"), "{hosts_mid}");
        // After reboot into gamma, TidyHosts removes BOTH beta and old-pc.
        r.write("/proc/sys/kernel/hostname", "gamma\n");
        assert_eq!(b.call("TidyHosts", &()).unwrap().reply, Reply::Bool(true));
        let hosts_after = r.read(HOSTS);
        assert!(hosts_after.contains("gamma"));
        assert!(!hosts_after.contains("beta") && !hosts_after.contains("old-pc"), "{hosts_after}");

        // RestoreBackup restores original file mode (e.g. 0o600) instead of widening to 0o644.
        let env_path = r.path(ENVIRONMENT);
        std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let env_base = sha256_file(&env_path);
        let bak_reply = b
            .call(
                "SetSystemEnvironment",
                &(
                    std::collections::HashMap::from([("FOO".to_string(), "bar".to_string())]),
                    Vec::<String>::new(),
                    Vec::<String>::new(),
                    env_base.as_str(),
                ),
            )
            .unwrap()
            .reply;
        let Reply::Text(bak_name) = bak_reply else { panic!("expected backup name") };
        // Remove the target file so restore creates it fresh; mode must still come back as 0o600.
        std::fs::remove_file(&env_path).unwrap();
        b.call("RestoreBackup", &("environment", bak_name.as_str())).unwrap();
        assert_eq!(std::fs::metadata(&env_path).unwrap().permissions().mode() & 0o7777, 0o600);
    }
}
