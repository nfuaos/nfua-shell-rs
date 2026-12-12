//! Old kernels: one family-aware classifier and planner for every caller (App Installer's clean-up,
//! the automatic prune after an update, the removal guard of every package plan).
//!
//! Kernels are sorted into families: NFUA's own (`linux-image-X.Y.Z-nfuaN`, source `linux-nfua`),
//! Canonical-signed generic (the Secure Boot fallback), unsigned generic, and any other flavour.
//! Protection is decided per family, never across one list, so a newer NFUA kernel can never push
//! the last signed generic kernel out.
//!
//! Hard locks (the pruner never crosses them): the running kernel, the newest NFUA kernel, the
//! newest signed generic kernel, at least one other kernel that started fine before, and at least two
//! kernels in all. Removal lists are exact package names (no globs), checked by an apt simulation.

use crate::debver;
use crate::error::{HelperError, Result};
use crate::packages::{self as pk, Change, Plan};
use crate::runner::{Io, Runner, Tool};
use crate::{points, read_optional, safety, store, Config};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

pub const BOOTED: &str = "/var/lib/nfua-install/kernels/booted.json";
pub const PINS: &str = "/etc/nfua-install/kernels.json";
pub const PRUNED_LOG: &str = "/var/lib/nfua-install/kernels/pruned.jsonl";
const BOOTED_ROWS: usize = 32;
const MIB: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Family {
    Nfua,
    GenericSigned,
    GenericUnsigned,
    Other(String),
}

impl Family {
    pub fn code(&self) -> String {
        match self {
            Family::Nfua => "nfua".into(),
            Family::GenericSigned => "generic-signed".into(),
            Family::GenericUnsigned => "generic-unsigned".into(),
            Family::Other(f) => format!("other:{f}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Installed,
    HalfConfigured,
    Unpacked,
    HalfInstalled,
    TriggersPending,
    ConfigFiles,
    NotInstalled,
}

impl State {
    fn from_abbrev(a: &str) -> Self {
        match a.as_bytes().get(1) {
            Some(b'i') => State::Installed,
            Some(b'F') => State::HalfConfigured,
            Some(b'U') => State::Unpacked,
            Some(b'H') => State::HalfInstalled,
            Some(b'W' | b't') => State::TriggersPending,
            Some(b'c') => State::ConfigFiles,
            _ => State::NotInstalled,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            State::Installed => "installed",
            State::HalfConfigured => "half-configured",
            State::Unpacked => "unpacked",
            State::HalfInstalled => "half-installed",
            State::TriggersPending => "triggers-pending",
            State::ConfigFiles => "config-files",
            State::NotInstalled => "not-installed",
        }
    }

    /// On disk in some form (everything but `rc` and gone).
    pub fn present(self) -> bool {
        !matches!(self, State::ConfigFiles | State::NotInstalled)
    }
}

/// One `linux-*` package as dpkg knows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pkg {
    pub name: String,
    pub version: String,
    pub source: String,
    pub state: State,
    pub held: bool,
    pub bytes: u64,
}

/// The query that feeds the inventory (one call).
pub const QUERY: &str = "${Package}\t${Version}\t${Architecture}\t${source:Package}\t${db:Status-Abbrev}\t${Installed-Size}\n";

fn plain_name(n: &str) -> bool {
    (3..=120).contains(&n.len())
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".+-".contains(&b))
        && n.as_bytes()[0].is_ascii_alphanumeric()
}

/// Parse `dpkg-query -W -f QUERY 'linux-*'`. Names with `:`, spaces or capitals are refused.
pub fn parse_dpkg(text: &str) -> Vec<Pkg> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let [name, version, _arch, source, abbrev, size] = f[..] else { return None };
            if !plain_name(name) || !name.starts_with("linux-") {
                return None;
            }
            let state = State::from_abbrev(abbrev);
            if state == State::NotInstalled {
                return None;
            }
            Some(Pkg {
                name: name.into(),
                version: version.into(),
                source: source.trim().into(),
                state,
                held: abbrev.starts_with('h'),
                bytes: size.trim().parse::<u64>().unwrap_or(0) * 1024,
            })
        })
        .collect()
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `X.Y.Z`.
fn kver(s: &str) -> bool {
    let p: Vec<&str> = s.split('.').collect();
    p.len() == 3 && p.iter().all(|x| digits(x))
}

/// The ABI (`uname -r` form) and family of a kernel image package; `None` for everything else
/// (metapackages, headers, modules, hostile names).
pub fn classify(name: &str, source: &str) -> Option<(String, Family)> {
    let rest = name.strip_prefix("linux-image-")?;
    let (unsigned, abi) = match rest.strip_prefix("unsigned-") {
        Some(a) => (true, a),
        None => (false, rest),
    };
    if !plain_name(abi) {
        return None;
    }
    // X.Y.Z-nfuaN
    if let Some((v, n)) = abi.split_once("-nfua") {
        if kver(v) && digits(n) && !unsigned {
            let fam = if source == "linux-nfua" { Family::Nfua } else { Family::Other("nfua?".into()) };
            return Some((abi.to_string(), fam));
        }
        return None;
    }
    // X.Y.Z-B-flavour
    let mut it = abi.splitn(3, '-');
    let (v, b, flavour) = (it.next()?, it.next()?, it.next()?);
    if !kver(v) || !digits(b) || flavour.is_empty() || !flavour.as_bytes()[0].is_ascii_lowercase() {
        return None;
    }
    if !flavour.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') {
        return None;
    }
    let fam = match flavour {
        "generic" if !unsigned && source.starts_with("linux-signed") => Family::GenericSigned,
        "generic" => Family::GenericUnsigned,
        f => Family::Other(f.to_string()),
    };
    Some((abi.to_string(), fam))
}

/// `7.0.0-43` for `7.0.0-43-generic`; the ABI itself for NFUA kernels.
pub fn number(abi: &str, fam: &Family) -> String {
    if *fam == Family::Nfua {
        return abi.to_string();
    }
    let mut it = abi.splitn(3, '-');
    match (it.next(), it.next()) {
        (Some(v), Some(b)) => format!("{v}-{b}"),
        _ => abi.to_string(),
    }
}

/// `[a-z0-9]+(-[a-z0-9]+)*`
fn word(w: &str) -> bool {
    !w.is_empty()
        && w.split('-').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// A package of kernel `abi` (exact names, or a `<word>` module family such as the NVIDIA modules).
pub fn of_abi(name: &str, abi: &str) -> bool {
    let name = name.replacen("-unsigned-", "-", 1);
    for exact in ["image", "modules", "modules-extra", "headers", "tools", "cloud-tools", "buildinfo"] {
        if name == format!("linux-{exact}-{abi}") {
            return true;
        }
    }
    let Some(head) = name.strip_suffix(&format!("-{abi}")) else { return false };
    ["linux-main-modules-", "linux-modules-", "linux-objects-", "linux-signatures-"]
        .iter()
        .any(|p| head.strip_prefix(p).is_some_and(word))
}

/// The common packages of a kernel number (`linux-headers-7.0.0-43`).
pub fn of_number(name: &str, number: &str) -> bool {
    ["headers", "tools", "cloud-tools"].iter().any(|k| name == format!("linux-{k}-{number}"))
}

#[derive(Debug, Clone)]
pub struct Kernel {
    pub abi: String,
    pub family: Family,
    pub image_pkg: String,
    pub image_version: String,
    pub state: State,
    pub held: bool,
    /// vmlinuz + initrd non-empty and the modules present.
    pub files_ok: bool,
    /// Seen as the running kernel once (booted.json).
    pub booted: bool,
    /// Packages on disk (image + companions), exact names.
    pub packages: BTreeSet<String>,
    /// `rc` leftovers of this ABI.
    pub residue: BTreeSet<String>,
    pub bytes: u64,
    pub boot_bytes: u64,
}

impl Kernel {
    pub fn known_good(&self, running: &str) -> bool {
        self.usable() && (self.booted || self.abi == running)
    }

    /// Fully installed with its boot files and modules: it can start this computer. Only usable
    /// kernels count as a fallback (an `rc` leftover or a kernel without its files never does).
    pub fn usable(&self) -> bool {
        self.state == State::Installed && self.files_ok
    }
}

/// What the planner keeps and why.
pub type Reasons = BTreeMap<String, Vec<&'static str>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub keep_nfua: usize,
    pub keep_generic: usize,
    pub keep_total: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self { keep_nfua: 2, keep_generic: 1, keep_total: 2 }
    }
}

impl Policy {
    /// From the auto-update settings; out-of-range values fall back, and the total never goes below 2.
    pub fn from_settings(v: &Value) -> Self {
        let d = Self::default();
        let get = |k: &str, lo: u64, hi: u64, def: usize| {
            v[k].as_u64().filter(|n| (lo..=hi).contains(n)).map_or(def, |n| n as usize)
        };
        Self {
            keep_nfua: get("keep_nfua", 1, 5, d.keep_nfua),
            keep_generic: get("keep_generic", 1, 5, d.keep_generic),
            keep_total: get("keep_total", 1, 10, d.keep_total).max(2),
        }
    }
}

/// Everything the selection looks at, read once.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub running: String,
    pub kernels: Vec<Kernel>,
    pub all: Vec<Pkg>,
    pub user_pins: BTreeSet<String>,
    pub grub_pins: BTreeSet<String>,
    pub secure_boot: bool,
    /// `booted.json` exists. Without any history the policy keeps kernels that can start as if they
    /// had started (conservative: more stays).
    pub history: bool,
}

fn file_size(p: &Path) -> u64 {
    fs::symlink_metadata(p).ok().filter(|m| m.is_file()).map_or(0, |m| m.len())
}

/// The booted kernels of `booted.json`.
pub fn booted(cfg: &Config) -> BTreeSet<String> {
    points::read_json(&cfg.path(BOOTED))
        .and_then(|v| v["kernels"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r["abi"].as_str().map(str::to_string))
        .collect()
}

/// `nfua-helperd --kernel-boot-ok`: the running kernel started this system fine.
pub fn record_booted(cfg: &Config) -> Result<String> {
    let abi = fs::read_to_string(cfg.path("/proc/sys/kernel/osrelease")).unwrap_or_default().trim().to_string();
    if abi.is_empty() || !plain_name(&format!("linux-{abi}")) {
        return Err(HelperError::failed("the running kernel could not be told"));
    }
    let now = store::unix_now_f64();
    let mut rows = points::read_json(&cfg.path(BOOTED)).and_then(|v| v["kernels"].as_array().cloned()).unwrap_or_default();
    match rows.iter_mut().find(|r| r["abi"] == abi.as_str()) {
        Some(r) => r["last_seen"] = now.into(),
        None => rows.push(json!({"abi": abi, "first_seen": now, "last_seen": now})),
    }
    rows.sort_by(|a, b| b["last_seen"].as_f64().unwrap_or(0.0).total_cmp(&a["last_seen"].as_f64().unwrap_or(0.0)));
    rows.truncate(BOOTED_ROWS);
    points::write_json(&cfg.path(BOOTED), &json!({"kernels": rows}), 0o644)?;
    Ok(abi)
}

fn pins(cfg: &Config, kernels: &[Kernel]) -> (BTreeSet<String>, BTreeSet<String>) {
    let user: BTreeSet<String> = points::read_json(&cfg.path(PINS))
        .and_then(|v| v["pins"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let mut texts = Vec::new();
    let grub = read_optional(&cfg.path("/etc/default/grub")).ok().flatten().unwrap_or_default();
    texts.extend(grub.lines().filter_map(|l| l.trim().strip_prefix("GRUB_DEFAULT=")).map(str::to_string));
    let env = read_optional(&cfg.path("/boot/grub/grubenv")).ok().flatten().unwrap_or_default();
    texts.extend(env.lines().filter_map(|l| l.strip_prefix("saved_entry=")).map(str::to_string));
    // A kernel is named by its ABI inside a menu path; the longest ABI that matches wins.
    let mut grub_pins = BTreeSet::new();
    for t in texts {
        if let Some(k) = kernels.iter().filter(|k| t.contains(&k.abi)).max_by_key(|k| k.abi.len()) {
            grub_pins.insert(k.abi.clone());
        }
    }
    (user, grub_pins)
}

/// Group the packages into kernels and read their files.
pub fn inventory(cfg: &Config, all: &[Pkg]) -> Vec<Kernel> {
    let booted = booted(cfg);
    let mut by_abi: BTreeMap<String, Kernel> = BTreeMap::new();
    for p in all {
        let Some((abi, family)) = classify(&p.name, &p.source) else { continue };
        let k = by_abi.entry(abi.clone()).or_insert_with(|| Kernel {
            abi: abi.clone(),
            family: family.clone(),
            image_pkg: p.name.clone(),
            image_version: p.version.clone(),
            state: p.state,
            held: false,
            files_ok: false,
            booted: booted.contains(&abi),
            packages: BTreeSet::new(),
            residue: BTreeSet::new(),
            bytes: 0,
            boot_bytes: 0,
        });
        // A signed image wins over its unsigned twin as the kernel's identity.
        if k.image_pkg.contains("-unsigned-") && !p.name.contains("-unsigned-") {
            k.image_pkg = p.name.clone();
            k.image_version = p.version.clone();
            k.state = p.state;
            k.family = family;
        }
    }
    for k in by_abi.values_mut() {
        for p in all.iter().filter(|p| of_abi(&p.name, &k.abi)) {
            if p.state.present() {
                k.packages.insert(p.name.clone());
                k.bytes += p.bytes;
                k.held |= p.held;
            } else {
                k.residue.insert(p.name.clone());
            }
        }
        let boot = cfg.path("/boot");
        let size = |n: &str| file_size(&boot.join(format!("{n}-{}", k.abi)));
        let modules = ["/lib/modules", "/usr/lib/modules"].iter().any(|m| cfg.path(&format!("{m}/{}/modules.dep", k.abi)).is_file());
        k.files_ok = size("vmlinuz") > 0 && size("initrd.img") > 0 && modules;
        k.boot_bytes = ["vmlinuz", "initrd.img", "System.map", "config"].iter().map(|n| size(n)).sum();
    }
    by_abi.into_values().collect()
}

fn newest<'a>(it: impl Iterator<Item = &'a Kernel>) -> Option<&'a Kernel> {
    it.max_by(|a, b| debver::compare(&a.image_version, &b.image_version).then_with(|| a.abi.cmp(&b.abi)))
}

fn by_newest<'a>(it: impl Iterator<Item = &'a Kernel>) -> Vec<&'a Kernel> {
    let mut v: Vec<&Kernel> = it.collect();
    v.sort_by(|a, b| debver::compare(&b.image_version, &a.image_version).then_with(|| b.abi.cmp(&a.abi)));
    v
}

/// The selection (B3 steps 1-7): every protected ABI with its reasons, and whether the one fallback
/// never started yet. `Err` = no previous kernel that is known good exists: prune nothing.
pub fn select(f: &Facts, policy: Policy) -> std::result::Result<(Reasons, bool), (String, String)> {
    let mut p: Reasons = BTreeMap::new();
    let add = |p: &mut Reasons, abi: &str, why: &'static str| {
        let v = p.entry(abi.to_string()).or_default();
        if !v.contains(&why) {
            v.push(why);
        }
    };
    let ks = &f.kernels;
    let in_family = |fam: Family| ks.iter().filter(move |k| k.family == fam);
    // INV-1
    add(&mut p, &f.running, "running");
    // INV-2: the newest NFUA kernel, even half-installed (never remove what an update just brought).
    let partial = |k: &&Kernel| {
        matches!(k.state, State::Installed | State::HalfConfigured | State::Unpacked | State::TriggersPending)
    };
    if let Some(k) = newest(in_family(Family::Nfua).filter(partial)) {
        add(&mut p, &k.abi, "newest-nfua");
        if k.state != State::Installed {
            add(&mut p, &k.abi, "partial-install");
        }
    }
    // INV-3: the Secure Boot fallback, and the newest of every other family (no family is emptied
    // automatically; an unsigned generic kernel never stands in for the signed one).
    if let Some(k) = newest(in_family(Family::GenericSigned)) {
        add(&mut p, &k.abi, "newest-signed-generic");
    }
    // The Secure Boot fallback is the newest signed generic kernel that can really start; a newer one
    // left as `rc` or without its boot files never stands in for it.
    if let Some(k) = newest(in_family(Family::GenericSigned).filter(|k| k.usable())) {
        add(&mut p, &k.abi, "secure-boot-fallback");
    }
    if let Some(k) = newest(in_family(Family::Nfua).filter(|k| k.usable())) {
        add(&mut p, &k.abi, "last-usable-nfua");
    }
    if let Some(k) = newest(in_family(Family::GenericUnsigned)) {
        add(&mut p, &k.abi, "newest-generic");
    }
    let others: BTreeSet<Family> = ks.iter().filter(|k| matches!(k.family, Family::Other(_))).map(|k| k.family.clone()).collect();
    for fam in others {
        if let Some(k) = newest(in_family(fam)) {
            add(&mut p, &k.abi, "newest-family");
        }
    }
    // Policy: more of each family, known good ones only. Only usable kept kernels fill the quota.
    for (fam, want) in [(Family::Nfua, policy.keep_nfua), (Family::GenericSigned, policy.keep_generic)] {
        for k in by_newest(in_family(fam.clone())) {
            if p.keys().filter(|a| ks.iter().any(|x| &x.abi == *a && x.family == fam && x.usable())).count() >= want {
                break;
            }
            if !p.contains_key(&k.abi) && (k.known_good(&f.running) || (!f.history && k.usable())) {
                add(&mut p, &k.abi, "keep-policy");
            }
        }
    }
    // INV-4: at least one previous kernel that is known good. When none is kept yet, the best other
    // kernel that can start joins: one that started before, then one already kept, then the running
    // kernel's family, then the signed generic one. Never started = the window says so.
    let mut not_booted = false;
    let has_fallback = ks.iter().any(|k| p.contains_key(&k.abi) && k.abi != f.running && k.known_good(&f.running));
    if !has_fallback {
        let running_family = ks.iter().find(|k| k.abi == f.running).map(|k| k.family.clone());
        let rank = |k: &&Kernel| {
            let fam = if Some(&k.family) == running_family.as_ref() {
                0
            } else if k.family == Family::GenericSigned {
                1
            } else {
                2
            };
            (u8::from(!k.booted), u8::from(!p.contains_key(&k.abi)), fam)
        };
        let usable = |k: &&Kernel| k.abi != f.running && k.state == State::Installed && k.files_ok;
        match by_newest(ks.iter().filter(usable)).into_iter().min_by_key(rank) {
            Some(k) => {
                let abi = k.abi.clone();
                not_booted = !k.booted;
                add(&mut p, &abi, "fallback");
            }
            None => {
                return Err(("no-fallback".into(), "there is no other kernel that can start this computer; nothing is removed".into()))
            }
        }
    }
    let total = policy.keep_total.max(2);
    for k in by_newest(ks.iter().filter(|k| k.state == State::Installed)) {
        if p.keys().filter(|a| ks.iter().any(|x| &x.abi == *a)).count() >= total {
            break;
        }
        if !p.contains_key(&k.abi) {
            add(&mut p, &k.abi, "keep-policy");
        }
    }
    // Hard pins.
    for k in ks {
        if k.held {
            add(&mut p, &k.abi, "held");
        }
        if f.user_pins.contains(&k.abi) {
            add(&mut p, &k.abi, "user-pin");
        }
        if f.grub_pins.contains(&k.abi) {
            add(&mut p, &k.abi, "grub-default");
        }
    }
    Ok((p, not_booted))
}

/// The exact removal list of the candidates: their packages, and the common packages of a kernel
/// number no kept kernel shares. A candidate with a held, critical or shared package stays.
pub fn removal(f: &Facts, keep: &mut Reasons) -> (BTreeSet<String>, BTreeSet<String>) {
    let kept_numbers: BTreeSet<String> =
        f.kernels.iter().filter(|k| keep.contains_key(&k.abi)).map(|k| number(&k.abi, &k.family)).collect();
    let kept_packages: BTreeSet<String> =
        f.kernels.iter().filter(|k| keep.contains_key(&k.abi)).flat_map(|k| k.packages.iter().cloned()).collect();
    let mut list = BTreeSet::new();
    let mut residue = BTreeSet::new();
    for k in &f.kernels {
        residue.extend(k.residue.iter().cloned());
        if keep.contains_key(&k.abi) {
            continue;
        }
        let n = number(&k.abi, &k.family);
        let mut mine: BTreeSet<String> = k.packages.clone();
        if !kept_numbers.contains(&n) {
            mine.extend(f.all.iter().filter(|p| p.state.present() && of_number(&p.name, &n)).map(|p| p.name.clone()));
        }
        let held = f.all.iter().any(|p| mine.contains(&p.name) && p.held);
        let critical = pk::check_critical(mine.iter().map(String::as_str)).is_err();
        if held || critical || mine.iter().any(|m| kept_packages.contains(m)) {
            keep.entry(k.abi.clone()).or_default().push(if held { "held" } else { "shares-common" });
            continue;
        }
        list.extend(mine);
    }
    (list, residue)
}

/// The last check on the final list (B3 step 10). Any failure = nothing runs.
pub fn final_check(f: &Facts, keep: &Reasons, list: &BTreeSet<String>) -> std::result::Result<(), String> {
    for k in f.kernels.iter().filter(|k| keep.contains_key(&k.abi)) {
        if let Some(p) = k.packages.iter().find(|p| list.contains(*p)) {
            return Err(format!("{p} belongs to the kept kernel {}", k.abi));
        }
    }
    if list.iter().any(|p| of_abi(p, &f.running)) {
        return Err("the running kernel would be removed".into());
    }
    let present: Vec<&Kernel> = f.kernels.iter().filter(|k| k.state.present()).collect();
    let gone = |k: &Kernel| k.packages.contains(&k.image_pkg) && list.contains(&k.image_pkg);
    for fam in [Family::Nfua, Family::GenericSigned] {
        if let Some(n) = newest(present.iter().copied().filter(|k| k.family == fam)) {
            if gone(n) {
                return Err(format!("the newest {} kernel {} would be removed", fam.code(), n.abi));
            }
        }
    }
    // The last usable kernel of the NFUA family and the last usable signed generic one (the Secure
    // Boot fallback) always stay, whatever newer half-installed or `rc` package exists.
    for fam in [Family::Nfua, Family::GenericSigned] {
        let usable: Vec<&&Kernel> = present.iter().filter(|k| k.family == fam && k.usable()).collect();
        if !usable.is_empty() && usable.iter().all(|k| gone(k)) {
            return Err(format!("the last usable {} kernel would be removed", fam.code()));
        }
    }
    let left = present.iter().filter(|k| !gone(k)).count();
    if present.len() >= 2 && left < 2 {
        return Err("fewer than two kernels would be left".into());
    }
    Ok(())
}

/// The kernel invariants for a set of packages dpkg is about to remove (the package manager hook,
/// under apt's lock): never the running kernel, never the last usable NFUA kernel, never the last
/// usable signed generic kernel. `allow` = the one ABI a typed Full Control request may remove (never
/// the running one).
pub fn invariant_check(f: &Facts, removing: &BTreeSet<String>, allow: Option<&str>) -> std::result::Result<(), String> {
    if let Some(p) = removing.iter().find(|p| of_abi(p, &f.running)) {
        return Err(format!("{p} belongs to the running kernel {}", f.running));
    }
    // Without its image or its main modules package a kernel cannot start.
    let gone = |k: &Kernel| removing.contains(&k.image_pkg) || removing.contains(&format!("linux-modules-{}", k.abi));
    for fam in [Family::Nfua, Family::GenericSigned] {
        let usable: Vec<&Kernel> = f.kernels.iter().filter(|k| k.family == fam && k.usable()).collect();
        let left = usable.iter().filter(|k| !gone(k) || allow == Some(k.abi.as_str())).count();
        if !usable.is_empty() && left == 0 {
            let names: Vec<&str> = usable.iter().map(|k| k.abi.as_str()).collect();
            return Err(format!("this would remove the last usable {} kernel ({})", fam.code(), names.join(", ")));
        }
    }
    Ok(())
}

/// Restore points (btrfs snapshots or copies) that still hold a kernel's files: they free nothing
/// until those points expire. `lstat` only.
pub fn held_by_points(cfg: &Config, abi: &str) -> usize {
    let file = format!("vmlinuz-{abi}");
    let mut n = 0;
    for store in [points::SNAPSHOTS, "/.snapshots"] {
        for e in safety::list(&cfg.path(store)) {
            let name = e.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if !points::is_id(name) {
                continue;
            }
            let hits = [e.join("snapshot/boot"), e.join("boot"), e.join("root/boot")]
                .iter()
                .any(|b| fs::symlink_metadata(b.join(&file)).is_ok());
            n += usize::from(hits);
        }
    }
    n
}

/// Free bytes of the filesystem that holds `/boot`, and its type.
pub fn boot_free(cfg: &Config) -> (Option<u64>, String) {
    let boot = cfg.path("/boot");
    let free = crate::dirfd::Dir::open(&boot).ok().and_then(|d| {
        // SAFETY: an all-zero value is valid for this plain C struct.
        let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor and an out-parameter that lives for the call.
        (unsafe { libc::fstatvfs(d.fd(), &mut v) } == 0).then(|| v.f_bavail * v.f_frsize)
    });
    let fs = safety::mounts(cfg)
        .unwrap_or_default()
        .iter()
        .rev()
        .find(|m| m.point == "/boot" || m.point == "/")
        .map(|m| m.fstype.clone())
        .unwrap_or_default();
    (free, fs)
}

/// Room a kernel update needs in `/boot` (B7): the largest kernel there (at least 160 MiB), for each
/// new kernel, with half again as margin.
pub fn boot_need(kernels: &[Kernel], new_kernels: usize) -> u64 {
    let largest = kernels.iter().map(|k| k.boot_bytes).max().unwrap_or(0).max(160 * MIB);
    largest.saturating_mul(new_kernels as u64).saturating_mul(3) / 2
}

/// Kernel image packages a plan installs.
pub fn new_kernels(plan: &Plan) -> usize {
    plan.install.iter().filter(|i| classify(&i.name, "linux-nfua").is_some()).count()
}

/// The planner with the real (or a scripted) system.
pub struct Kernels {
    pub cfg: Config,
    pub runner: Arc<dyn Runner>,
    /// `uname -r` from the kernel itself (production); compared with `/proc`.
    pub uname: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct KernelPlan {
    pub value: Value,
    pub packages: Vec<String>,
    pub residue: Vec<String>,
    pub refused: bool,
}

fn refuse(code: &str, text: &str) -> Value {
    json!({"code": code, "text": text})
}

impl Kernels {
    pub fn new(cfg: &Config, runner: Arc<dyn Runner>) -> Self {
        let uname = (cfg.root == Path::new("/")).then(|| {
            // SAFETY: an all-zero value is valid for this plain C struct.
            let mut u: libc::utsname = unsafe { std::mem::zeroed() };
            // SAFETY: an out-parameter that lives for the call.
            if unsafe { libc::uname(&mut u) } != 0 {
                return String::new();
            }
            let bytes: Vec<u8> = u.release.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        });
        Self { cfg: cfg.clone(), runner, uname }
    }

    fn run(&self, tool: Tool, args: &[&str]) -> Result<crate::runner::Output> {
        self.runner.run_io(tool, args, Io { env: pk::APT_ENV, ..Io::default() }).map_err(HelperError::failed)
    }

    /// Read everything the plan needs. `Err((code, text))` = the plan is refused before it starts.
    pub fn facts(&self) -> std::result::Result<Facts, (String, String)> {
        let r = |c: &str, t: String| (c.to_string(), t);
        let running = fs::read_to_string(self.cfg.path("/proc/sys/kernel/osrelease")).unwrap_or_default().trim().to_string();
        if running.is_empty() || self.uname.as_ref().is_some_and(|u| *u != running) {
            return Err(r("running-unknown", "the running kernel could not be told; nothing is removed".into()));
        }
        let o = self.run(Tool::DpkgQuery, &["-W", "-f", QUERY, "linux-*"]).map_err(|e| r("inventory", e.message))?;
        // dpkg-query exits 1 when one of the patterns matched nothing; the output still counts.
        if o.stdout.trim().is_empty() {
            return Err(r("inventory", format!("the kernel packages could not be read: {}", o.why())));
        }
        let all = parse_dpkg(&o.stdout);
        let kernels = inventory(&self.cfg, &all);
        if !kernels.iter().any(|k| matches!(k.family, Family::Nfua | Family::GenericSigned | Family::GenericUnsigned)) {
            return Err(r("no-kernels", "no NFUA or generic kernel package was found".into()));
        }
        let (user_pins, grub_pins) = pins(&self.cfg, &kernels);
        let history = self.cfg.path(BOOTED).is_file();
        Ok(Facts { running, kernels, all, user_pins, grub_pins, secure_boot: points::secure_boot(&self.cfg), history })
    }

    /// Why nothing may be removed now: an interrupted install, a package manager at work, a restore
    /// waiting for the next start.
    fn blocked(&self) -> Option<(String, String)> {
        let state = self.cfg.state_dir(points::STATE);
        if state.join("pending.json").exists() || state.join("running.json").exists() {
            return Some(("restore-pending".into(), "a restore is waiting for the next restart; old kernels are removed after it".into()));
        }
        for lock in ["/var/lib/dpkg/lock-frontend", "/var/lib/dpkg/lock"] {
            if store::lock_held(&self.cfg.path(lock)) {
                return Some(("busy".into(), "another package manager is running".into()));
            }
        }
        match self.run(Tool::Dpkg, &["--audit"]) {
            Ok(o) if o.stdout.trim().is_empty() => None,
            Ok(_) => Some(("dpkg-audit".into(), "finish the interrupted install first (some packages are half set up)".into())),
            Err(e) => Some(("dpkg-audit".into(), e.message)),
        }
    }

    /// Simulate the purge and take in removals that are companions of candidate kernels (3 rounds).
    fn closure(&self, f: &Facts, keep: &Reasons, list: &mut BTreeSet<String>) -> std::result::Result<(), (String, String)> {
        let candidates: Vec<&Kernel> = f.kernels.iter().filter(|k| !keep.contains_key(&k.abi)).collect();
        for _ in 0..3 {
            let c = Change::new("purge", list.iter().cloned().collect(), Default::default());
            let words = pk::command(&c, true, None).map_err(|e| ("simulation".to_string(), e.message))?;
            let w: Vec<&str> = words.iter().map(String::as_str).collect();
            let o = self.run(Tool::AptGet, &w).map_err(|e| ("simulation".to_string(), e.message))?;
            let plan = Plan::parse(&format!("{}\n{}", o.stdout, o.stderr), o.code);
            if !plan.ok {
                return Err(("simulation".into(), plan.errors.join("; ")));
            }
            if let Some(i) = plan.install.iter().chain(&plan.upgrade).chain(&plan.downgrade).next() {
                return Err(("simulation".into(), format!("removing these kernels would install or change {}", i.name)));
            }
            let extra: Vec<String> =
                plan.remove.iter().map(|i| pk::base(&i.name).to_string()).filter(|n| !list.contains(n)).collect();
            if extra.is_empty() {
                return Ok(());
            }
            let (ours, foreign): (Vec<String>, Vec<String>) =
                extra.into_iter().partition(|n| candidates.iter().any(|k| of_abi(n, &k.abi)));
            if !foreign.is_empty() {
                return Err(("extra-removals".into(), format!("removing these kernels would also remove: {}", foreign.join(", "))));
            }
            list.extend(ours);
        }
        Err(("simulation".into(), "the removal list did not settle".into()))
    }

    /// The plan, as JSON for the window (`KernelPlan`), and its exact lists.
    pub fn plan(&self, policy: Policy) -> KernelPlan {
        let (free, fs_type) = boot_free(&self.cfg);
        let base = |refuse_v: Value| {
            json!({"running": null, "secure_boot": points::secure_boot(&self.cfg), "kernels": [], "packages": [], "residue": [],
                   "bytes": 0, "boot_bytes": 0, "boot_free": free, "boot_fs": fs_type, "refuse": refuse_v,
                   "undo": self.undo(), "fallback_not_booted": false})
        };
        let out = |v: Value, packages: Vec<String>, residue: Vec<String>, refused: bool| {
            let mut v = v;
            v["plan_id"] = json!(plan_id(&v));
            KernelPlan { value: v, packages, residue, refused }
        };
        let f = match self.facts() {
            Ok(f) => f,
            Err((c, t)) => return out(base(refuse(&c, &t)), vec![], vec![], true),
        };
        let rows = |keep: &Reasons, list: &BTreeSet<String>| -> Vec<Value> {
            f.kernels
                .iter()
                .map(|k| {
                    let why = keep.get(&k.abi).cloned().unwrap_or_default();
                    let mut v = json!({
                        "abi": k.abi, "family": k.family.code(), "version": k.image_version, "state": k.state.code(),
                        "booted": k.booted, "files_ok": k.files_ok, "keep": keep.contains_key(&k.abi), "why": why,
                        "packages": k.packages, "bytes": k.bytes, "boot_bytes": k.boot_bytes,
                    });
                    if !keep.contains_key(&k.abi) && k.packages.iter().any(|p| list.contains(p)) {
                        v["held_by_points"] = held_by_points(&self.cfg, &k.abi).into();
                    }
                    v
                })
                .collect()
        };
        let mut v = base(Value::Null);
        v["running"] = json!(f.running);
        v["secure_boot"] = json!(f.secure_boot);
        if let Some((c, t)) = self.blocked() {
            let none = Reasons::new();
            v["kernels"] = json!(rows(&none, &BTreeSet::new()));
            v["refuse"] = refuse(&c, &t);
            return out(v, vec![], vec![], true);
        }
        let (mut keep, not_booted) = match select(&f, policy) {
            Ok(x) => x,
            Err((c, t)) => {
                v["refuse"] = refuse(&c, &t);
                return out(v, vec![], vec![], true);
            }
        };
        let (mut list, residue) = removal(&f, &mut keep);
        if !list.is_empty() {
            if let Err((c, t)) = self.closure(&f, &keep, &mut list) {
                v["kernels"] = json!(rows(&keep, &BTreeSet::new()));
                v["refuse"] = refuse(&c, &t);
                return out(v, vec![], vec![], true);
            }
        }
        if let Err(why) = final_check(&f, &keep, &list) {
            v["refuse"] = refuse("assert", &why);
            return out(v, vec![], vec![], true);
        }
        let bytes: u64 = f.all.iter().filter(|p| list.contains(&p.name)).map(|p| p.bytes).sum();
        let boot_bytes: u64 = f.kernels.iter().filter(|k| list.contains(&k.image_pkg)).map(|k| k.boot_bytes).sum();
        v["kernels"] = json!(rows(&keep, &list));
        v["packages"] = json!(list);
        v["residue"] = json!(residue);
        v["bytes"] = json!(bytes);
        v["boot_bytes"] = json!(boot_bytes);
        v["fallback_not_booted"] = json!(not_booted);
        out(v, list.into_iter().collect(), residue.into_iter().collect(), false)
    }

    /// `restore-point` when the package manager hook makes a restore point before the purge.
    fn undo(&self) -> &'static str {
        if points::load_settings(&self.cfg).get("enabled") == Some(&Value::Bool(true)) { "restore-point" } else { "none" }
    }

    /// The removal guard of every package plan (B8.4): no plan may remove a package of a protected
    /// kernel. With `override_abi` (a typed Full Control request) that one kernel may go, never the
    /// running one.
    pub fn guard(&self, removes: &[String], override_abi: Option<&str>) -> Result<()> {
        let touches = removes.iter().any(|n| pk::base(n).starts_with("linux-"));
        if !touches {
            return Ok(());
        }
        let f = self.facts().map_err(|(_, t)| HelperError::invalid(format!("kernel packages would change, but {t}")))?;
        let (keep, _) = select(&f, Policy::default()).unwrap_or_else(|_| {
            // No fallback: every present kernel is protected.
            (f.kernels.iter().map(|k| (k.abi.clone(), vec!["fallback"])).collect(), false)
        });
        for n in removes.iter().map(|n| pk::base(n)) {
            if of_abi(n, &f.running) {
                return Err(HelperError::invalid(format!("this would remove the running kernel {} ({n})", f.running)));
            }
            for k in f.kernels.iter().filter(|k| keep.contains_key(&k.abi) && k.packages.contains(n)) {
                if override_abi == Some(k.abi.as_str()) {
                    continue;
                }
                let why = keep[&k.abi].join(", ");
                return Err(HelperError::invalid(format!("this would remove a protected kernel: {} ({why})", k.abi)));
            }
        }
        Ok(())
    }
}

/// `sha256` of the plan's canonical JSON without `plan_id` (keys are sorted by serde_json's map).
pub fn plan_id(v: &Value) -> String {
    let mut c = v.clone();
    if let Some(o) = c.as_object_mut() {
        o.remove("plan_id");
        // Free space moves all the time; it is not part of what the user agreed to.
        o.remove("boot_free");
    }
    crate::hash::sha256_hex(c.to_string().as_bytes())
}

/// One row of the prune history that Installed Updates shows.
pub fn log_pruned(cfg: &Config, removed: &[String], bytes: u64, auto: bool) {
    use std::io::Write;
    let path = cfg.path(PRUNED_LOG);
    let _ = store::ensure_dir(path.parent().unwrap_or(Path::new("/")), 0o755);
    let row = json!({"time": store::unix_now_f64(), "removed": removed, "bytes": bytes, "auto": auto});
    let f = fs::OpenOptions::new().create(true).append(true).open(&path);
    if let Ok(mut f) = f {
        let _ = writeln!(f, "{row}");
    }
}

#[cfg(test)]
mod tests;
