//! `io.github.nfuaos.Firewall1`: the firewall through `ufw`.
//!
//! A request never reaches `ufw` as text: every rule is built word by word from checked fields. What
//! `ufw` cannot hold (names, groups, network types, rules that are switched off) is kept in
//! `state.json`, in the old helper's format, with the `ufw` rules each entry was made of. A rule for one
//! network type becomes one `ufw` rule per network of that type that is here.
//!
//! Every change works on a byte copy: when a step fails, `ufw`'s files and `state.json` come back.

use super::{alias, args, brief, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::hash::sha256_hex;
use crate::runner::{Runner, Tool};
use crate::{packages, read_optional, safety, store, Config};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use zbus::message::Body;
use zbus::zvariant::{OwnedValue, Value as ZValue};

const READ: &str = "io.github.nfuaos.firewall.read";
const CHANGE: &str = "io.github.nfuaos.firewall.change";
const SWITCH: &str = "io.github.nfuaos.firewall.switch";

pub static INFO: Info = Info {
    key: "firewall",
    iface: "io.github.nfuaos.Firewall1",
    path: "/io/github/nfuaos/Firewall1",
    state_dir: "nfua-firewall",
    methods: METHODS,
    signals: super::CHANGED,
    properties: &[],
};

const METHODS: &[Method] = &[
    method("GetState", &[], &[("state", "s")]),
    method("GetRuleset", &[], &[("text", "s")]),
    method("ExportPolicy", &[], &[("policy", "s")]),
    method("AddRule", &[("rule", "a{sv}")], &[("id", "s")]),
    method("UpdateRule", &[("id", "s"), ("rule", "a{sv}")], &[("new_id", "s")]),
    method("SetRulesEnabled", &[("ids", "as"), ("enabled", "b")], &[]),
    method("DeleteRules", &[("ids", "as")], &[]),
    method("SetAllowedApp", &[("key", "s"), ("private", "b"), ("public", "b")], &[]),
    method("SetEnabled", &[("on", "b"), ("add_first", "aa{sv}")], &[]),
    method("SetBlockAll", &[("profile", "s"), ("on", "b")], &[]),
    method("SetNetworkCategory", &[("iface", "s"), ("category", "s")], &[]),
    method("SetLogging", &[("level", "s")], &[]),
    method("UpdateAppProfile", &[("name", "s"), ("ports", "s")], &[]),
    method("SetFileSharing", &[("on", "b")], &[]),
    method("GetFileSharing", &[], &[("allowed", "b")]),
    method("SetVpnKillSwitch", &[("on", "b"), ("options", "a{sv}")], &[]),
    method("GetVpnKillSwitch", &[], &[("state", "s")]),
    method("RestoreDefaults", &[], &[("backup", "s")]),
    method("ImportPolicy", &[("policy", "s")], &[("backup", "s")]),
    // Additions of this helper.
    method("SetDefaults", &[("incoming", "s"), ("outgoing", "s"), ("routed", "s")], &[]),
    alias("GetStatus", "GetState", &[], &[("state", "s")]),
    method("DeleteRule", &[("id", "s")], &[]),
    alias("Reset", "RestoreDefaults", &[], &[("backup", "s")]),
];

const PROFILES: &[&str] = &["private", "public"];
const ACTIONS: &[&str] = &["allow", "deny", "reject", "limit"];
const LEVELS: &[&str] = &["off", "low", "medium", "high", "full"];
/// Rules that belong to a switch and are changed only through it.
const PROTECTED: &[&str] = &["block-all-", "killswitch-"];
const FIELDS: &[&str] = &[
    "name", "description", "group", "direction", "action", "protocol", "local_ports", "remote_ports",
    "local_addresses", "remote_addresses", "profiles", "app", "program", "interface", "enabled",
];
const POLICY: &str = "nfua-firewall-policy";
const UFW_CONF: &str = "/etc/ufw/ufw.conf";
const UFW_DEFAULTS: &str = "/etc/default/ufw";
const APPS: &str = "/etc/ufw/applications.d";
/// Profile files this system installed itself: the only ones that may be changed.
const OWN_PROFILES: &str = "nfua-fw-";
const SHARING: &[&str] = &["File and Printer Sharing", "Network Discovery"];
/// Profiles that are only ever opened to the networks' own addresses.
const LAN_ONLY: &[&str] = &[
    "File and Printer Sharing", "Network Discovery", "Game Store Streaming", "Game Store LAN Transfers",
    "NFUA Phone Link",
];
const LAN4: &[&str] =
    &["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "224.0.0.0/24", "239.255.255.250"];
const LAN6: &[&str] = &["fe80::/10", "fc00::/7", "ff02::/16"];

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

fn lan_only(name: &str) -> bool {
    LAN_ONLY.contains(&name) || packages::facts("lan-only").any(|n| n == name)
}

// ---------------------------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------------------------

/// One `ufw` rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Spec {
    action: String,
    direction: String,
    iface: String,
    proto: String,
    src: String,
    sport: String,
    dst: String,
    dport: String,
    app: String,
    comment: String,
}

fn or_any(s: &str) -> &str {
    if matches!(s, "" | "0.0.0.0/0" | "::/0") { "any" } else { s }
}

impl Spec {
    /// Equal keys match the same traffic.
    fn key(&self) -> String {
        let (proto, dport, sport) = if self.app.is_empty() {
            (or_any(&self.proto), or_any(&self.dport), or_any(&self.sport))
        } else {
            ("app", self.app.as_str(), "any")
        };
        [&self.action, &self.direction, &self.iface, proto, or_any(&self.src), sport, or_any(&self.dst), dport].join("|")
    }

    /// The words for `ufw`. `before` = `prepend`, `delete` or nothing.
    fn words<'a>(&'a self, before: &'a str) -> Vec<&'a str> {
        let mut w: Vec<&str> = if before.is_empty() { vec![] } else { vec![before] };
        w.extend([self.action.as_str(), &self.direction]);
        let mut pair = |k, v| w.extend([k, v]);
        if !self.iface.is_empty() {
            pair("on", self.iface.as_str());
        }
        if self.app.is_empty() && or_any(&self.proto) != "any" {
            pair("proto", &self.proto);
        }
        pair("from", or_any(&self.src));
        if !self.sport.is_empty() {
            pair("port", &self.sport);
        }
        pair("to", or_any(&self.dst));
        if !self.app.is_empty() {
            pair("app", &self.app);
        } else if !self.dport.is_empty() {
            pair("port", &self.dport);
        }
        if before != "delete" && !self.comment.is_empty() {
            pair("comment", &self.comment);
        }
        w
    }
}

/// One rule of the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Rule {
    name: String,
    description: String,
    group: String,
    direction: String,
    action: String,
    protocol: String,
    local_ports: String,
    remote_ports: String,
    local_addresses: Vec<String>,
    remote_addresses: Vec<String>,
    profiles: Vec<String>,
    app: String,
    program: String,
    interface: String,
    enabled: bool,
    /// The `ufw` rules it is made of now.
    applied: Vec<Spec>,
}

impl Rule {
    /// A rule without conditions, for every network.
    fn plain(name: String, group: &str, description: &str, direction: &str, action: &str) -> Self {
        Rule {
            name, group: group.into(), description: description.into(), direction: direction.into(),
            action: action.into(), protocol: "any".into(), enabled: true,
            profiles: PROFILES.iter().map(|p| p.to_string()).collect(), ..Rule::default()
        }
    }

    fn specs(&self, net: &Networks) -> Vec<Spec> {
        let every = PROFILES.iter().all(|p| self.profiles.iter().any(|x| x == p));
        let ifaces: Vec<String> = if !self.interface.is_empty() {
            vec![self.interface.clone()]
        } else if every {
            vec![String::new()]
        } else {
            net.here.iter().map(|i| i.0.clone()).filter(|i| self.profiles.iter().any(|p| p == net.category(i))).collect()
        };
        let several = [&self.local_ports, &self.remote_ports].iter().any(|p| p.contains([',', ':']));
        let protos: &[&str] = match self.protocol.as_str() {
            _ if !self.app.is_empty() => &["any"],
            "any" if several => &["tcp", "udp"],
            "tcp" => &["tcp"],
            "udp" => &["udp"],
            _ => &["any"],
        };
        let any = [String::new()];
        fn or<'a>(l: &'a [String], any: &'a [String; 1]) -> &'a [String] {
            if l.is_empty() { any } else { l }
        }
        let mut out = Vec::new();
        for iface in &ifaces {
            for proto in protos {
                for l in or(&self.local_addresses, &any) {
                    for r in or(&self.remote_addresses, &any) {
                        if !l.is_empty() && !r.is_empty() && l.contains(':') != r.contains(':') {
                            continue;
                        }
                        // For outgoing traffic this PC is the source.
                        let here = (l.clone(), self.local_ports.clone());
                        let there = (r.clone(), self.remote_ports.clone());
                        let ((src, sport), (dst, dport)) = if self.direction == "in" { (there, here) } else { (here, there) };
                        out.push(Spec {
                            action: self.action.clone(), direction: self.direction.clone(), iface: iface.clone(),
                            proto: proto.to_string(), src, sport, dst, dport, app: self.app.clone(),
                            comment: self.name.clone(),
                        });
                    }
                }
            }
        }
        out
    }
}

/// A rule in `ufw`'s own files, as the user sees it: the IPv4 and IPv6 twins are one.
#[derive(Debug, Clone)]
struct Found {
    spec: Spec,
    route: bool,
    families: BTreeSet<u8>,
    protos: BTreeSet<String>,
}

impl Found {
    fn key(&self) -> String {
        format!("{}{}", if self.route { "route:" } else { "" }, self.spec.key())
    }
    fn id(&self) -> String {
        format!("ufw-{}", &sha256_hex(self.key().as_bytes())[..12])
    }

    /// A rule made outside this helper, in the window's words.
    fn rule(&self, net: &Networks) -> Rule {
        let s = &self.spec;
        let addr = |a: &str| if or_any(a) == "any" { vec![] } else { vec![a.to_string()] };
        let inbound = s.direction == "in";
        let (me, peer) = if inbound { (&s.dst, &s.src) } else { (&s.src, &s.dst) };
        let (here, there) = if inbound { (&s.dport, &s.sport) } else { (&s.sport, &s.dport) };
        let profiles = if s.iface.is_empty() { PROFILES.to_vec() } else { vec![net.category(&s.iface)] };
        let one = self.protos.len() == 1 && s.app.is_empty();
        let mut r = Rule {
            name: s.comment.clone(), direction: s.direction.clone(), action: s.action.clone(),
            protocol: if one { or_any(&s.proto).into() } else { "any".into() }, app: s.app.clone(),
            interface: s.iface.clone(), local_ports: here.clone(), remote_ports: there.clone(),
            local_addresses: addr(me), remote_addresses: addr(peer),
            profiles: profiles.iter().map(|p| p.to_string()).collect(), enabled: true, ..Rule::default()
        };
        if r.name.is_empty() {
            let verb = if r.action == "deny" { "block" } else { &r.action };
            let port = if inbound { &r.local_ports } else { &r.remote_ports };
            let proto = if r.protocol == "any" { String::new() } else { r.protocol.to_uppercase() };
            let what = match format!("{proto} {port}").trim() {
                _ if !r.app.is_empty() => r.app.clone(),
                "" => "all traffic".into(),
                t => t.into(),
            };
            let who = r.remote_addresses.first().map(|a| format!(" {} {a}", if inbound { "from" } else { "to" }));
            r.name = format!("ufw: {verb} {what}{}", who.unwrap_or_default());
        }
        r
    }
}

/// The `### tuple ###` lines of `user.rules` and `user6.rules`.
fn parse_tuples(text: &str, family: u8, out: &mut Vec<Found>) {
    for l in text.lines().filter_map(|l| l.strip_prefix("### tuple ###")) {
        let (body, hex) = l.split_once(" comment=").unwrap_or((l, ""));
        let f: Vec<&str> = body.split_whitespace().collect();
        if f.len() != 7 && f.len() != 9 {
            continue;
        }
        let bytes: Vec<u8> =
            hex.trim().as_bytes().chunks(2).filter_map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()).collect();
        let word = |s: &str| if s == "any" { String::new() } else { s.to_string() };
        let app = if f.len() == 9 && f[6] != "-" { f[6].replace("%20", " ") } else { String::new() };
        let last = f[f.len() - 1];
        let (direction, iface) = last.split_once('_').unwrap_or((last, ""));
        let (route, action) = f[0].split_once(':').map_or((false, f[0]), |x| (x.0 == "route", x.1));
        let addr = |s: &str| if or_any(s) == "any" { String::new() } else { s.to_string() };
        let ports = |s: &str| if app.is_empty() { word(s) } else { String::new() };
        let spec = Spec {
            action: action.into(), direction: direction.into(), iface: iface.into(),
            proto: if app.is_empty() { f[1].into() } else { "any".into() }, dport: ports(f[2]), dst: addr(f[3]),
            sport: ports(f[4]), src: addr(f[5]), app, comment: String::from_utf8_lossy(&bytes).into_owned(),
        };
        let new = Found { spec, route, families: [family].into(), protos: [f[1].to_string()].into() };
        match out.iter_mut().find(|o| o.key() == new.key()) {
            Some(o) => {
                o.families.extend(new.families);
                o.protos.extend(new.protos);
            }
            None => out.push(new),
        }
    }
}

/// The networks of this computer and the type the user gave each one.
#[derive(Debug, Default)]
struct Networks {
    /// Name and state.
    here: Vec<(String, String)>,
    types: BTreeMap<String, String>,
}

impl Networks {
    /// Unknown networks are public.
    fn category(&self, iface: &str) -> &'static str {
        if self.types.get(iface).is_some_and(|t| t == "private") { "private" } else { "public" }
    }
    fn all(&self) -> BTreeMap<&str, &'static str> {
        self.here.iter().map(|i| &i.0).chain(self.types.keys()).map(|n| (n.as_str(), self.category(n))).collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

/// Request values as JSON; other types than texts, flags and lists of texts become `null`, which no
/// field accepts.
fn plain(map: HashMap<String, OwnedValue>) -> Map<String, Value> {
    fn one(v: &ZValue<'_>) -> Value {
        match v {
            ZValue::Str(s) => json!(s.as_str()),
            ZValue::Bool(b) => json!(b),
            ZValue::Array(a) => a.iter().map(one).collect(),
            ZValue::Value(v) => one(v),
            _ => Value::Null,
        }
    }
    map.iter().map(|(k, v)| (k.clone(), one(v))).collect()
}

/// A list of texts, or one text with commas (the clients send both forms).
fn texts(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::String(s) => Some(s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(|s| s.trim().to_string())).collect(),
        _ => None,
    }
}

fn check_name(n: &str) -> Result<()> {
    let ok = (1..=80).contains(&n.chars().count()) && !n.starts_with('-') && !n.contains('\'') && !n.chars().any(char::is_control);
    if ok { Ok(()) } else { invalid("a rule needs a name of 1 to 80 characters, without ' or control characters, not starting with -") }
}

fn check_addresses(v: &Value, what: &str) -> Result<Vec<String>> {
    let list = texts(v).ok_or_else(|| HelperError::invalid(format!("{what} must be a list of addresses")))?;
    let mut out = Vec::new();
    for a in list {
        match safety::check_address(&a)? {
            Some(a) if !out.contains(&a) => out.push(a),
            _ => {}
        }
    }
    if out.len() > 10 { invalid("at most 10 addresses in one rule") } else { Ok(out) }
}

/// Everything about a rule that can be told without looking at the system.
fn check_rule(f: &Map<String, Value>) -> Result<Rule> {
    if let Some(k) = f.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return invalid(format!("unknown field {:?}", brief(k)));
    }
    let text = |k: &str, other: &str| -> Result<String> {
        match f.get(k) {
            None => Ok(other.into()),
            Some(Value::String(s)) => Ok(s.trim().into()),
            Some(_) => invalid(format!("{k} must be a text")),
        }
    };
    let choice = |k: &str, all: &[&str]| -> Result<String> {
        let v = text(k, all[0])?;
        if all.contains(&v.as_str()) { Ok(v) } else { invalid(format!("the {k} must be one of: {}", all.join(", "))) }
    };
    let name = text("name", "")?;
    check_name(&name)?;
    let mut r = Rule {
        name, direction: choice("direction", &["in", "out"])?, action: choice("action", ACTIONS)?,
        protocol: choice("protocol", &["any", "tcp", "udp"])?, app: text("app", "")?,
        ..Rule::default()
    };
    for (k, max, to) in [("description", 400, &mut r.description), ("group", 80, &mut r.group)] {
        *to = text(k, "")?;
        if to.chars().count() > max || to.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
            return invalid(format!("the {k} is too long or has control characters"));
        }
    }
    // With "any" several ports become one rule for tcp and one for udp.
    r.local_ports = safety::check_ports(&text("local_ports", "")?, "tcp")?;
    r.remote_ports = safety::check_ports(&text("remote_ports", "")?, "tcp")?;
    if !r.app.is_empty() && (r.protocol != "any" || !r.local_ports.is_empty() || !r.remote_ports.is_empty()) {
        return invalid("a rule for an application profile takes its ports from the profile");
    }
    let none = json!([]);
    r.local_addresses = check_addresses(f.get("local_addresses").unwrap_or(&none), "local_addresses")?;
    r.remote_addresses = check_addresses(f.get("remote_addresses").unwrap_or(&none), "remote_addresses")?;
    let (l, p) = (&r.local_addresses, &r.remote_addresses);
    if !l.is_empty() && !p.is_empty() && !l.iter().any(|a| p.iter().any(|b| a.contains(':') == b.contains(':'))) {
        return invalid("local and remote addresses are of different IP versions");
    }
    let profiles = f.get("profiles").map_or(Some(PROFILES.iter().map(|p| p.to_string()).collect()), texts);
    let profiles = profiles.filter(|l: &Vec<String>| !l.is_empty() && l.iter().all(|p| PROFILES.contains(&p.as_str())));
    let Some(mut profiles) = profiles else { return invalid("a rule needs a network type: private, public or both") };
    profiles.sort();
    profiles.dedup();
    r.profiles = profiles;
    r.program = text("program", "")?;
    if !r.program.is_empty() && (!r.program.starts_with('/') || r.program.len() > 4096 || r.program.chars().any(char::is_control)) {
        return invalid("a program is a full path");
    }
    r.interface = text("interface", "")?;
    if !r.interface.is_empty() {
        safety::check_iface(&r.interface)?;
    }
    r.enabled = match f.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return invalid("enabled must be true or false"),
    };
    if r.action == "limit" && r.direction != "in" {
        return invalid("rate-limited rules are for incoming connections");
    }
    Ok(r)
}

/// The parts of a kill switch that were asked for.
#[derive(Debug, Clone, PartialEq)]
struct KillSwitch {
    name: String,
    lan: bool,
    tunnels: Vec<String>,
    /// Address, ports, protocol.
    servers: Vec<(String, String, String)>,
}

/// `1.2.3.4`, `1.2.3.4:51820/udp`, `[2001:db8::1]:443/tcp`.
fn check_server(raw: &str) -> Result<(String, String, String)> {
    let bad = || HelperError::invalid(format!("not a VPN server address: {:?}", brief(raw)));
    let s = raw.trim();
    let (s, proto) = match s.rsplit_once('/') {
        Some((h, p)) if ["tcp", "udp", "any"].contains(&p.to_ascii_lowercase().as_str()) => (h, p.to_ascii_lowercase()),
        _ => (s, "any".into()),
    };
    let (host, port) = if let Some(r) = s.strip_prefix('[') {
        let (h, rest) = r.split_once(']').ok_or_else(bad)?;
        (h, if rest.is_empty() { "" } else { rest.strip_prefix(':').ok_or_else(bad)? })
    } else if s.matches(':').count() == 1 {
        s.split_once(':').unwrap_or((s, ""))
    } else {
        (s, "")
    };
    // "Any address" would open everything the switch is there to close.
    let host = safety::check_address(host)?.ok_or_else(bad)?;
    Ok((host, safety::check_ports(port, "tcp")?, proto))
}

fn check_kill_switch(o: &Map<String, Value>) -> Result<KillSwitch> {
    if let Some(k) = o.keys().find(|k| !["vpn_name", "allow_lan", "interfaces", "endpoints"].contains(&k.as_str())) {
        return invalid(format!("unknown option {:?}", brief(k)));
    }
    let name = o.get("vpn_name").map_or(Some("VPN"), Value::as_str).map(str::trim);
    let name = name.ok_or_else(|| HelperError::invalid("the VPN name must be a text"))?;
    let name = if name.is_empty() { "VPN" } else { name };
    // It becomes a part of rule names.
    check_name(name)?;
    if name.chars().count() > 40 {
        return invalid("the VPN name is too long");
    }
    let lan = o.get("allow_lan").map_or(Some(true), Value::as_bool);
    let lan = lan.ok_or_else(|| HelperError::invalid("allow_lan must be true or false"))?;
    let list = |k: &str| o.get(k).map_or(Some(vec![]), texts).ok_or_else(|| HelperError::invalid(format!("{k} must be a list")));
    let mut tunnels = list("interfaces")?;
    tunnels.dedup();
    for t in &tunnels {
        // A + at the end stands for every number.
        safety::check_iface(t.strip_suffix('+').unwrap_or(t))?;
    }
    if tunnels.is_empty() {
        tunnels = vec!["tun+".into(), "wg+".into()];
    }
    let servers = list("endpoints")?.iter().map(|e| check_server(e)).collect::<Result<Vec<_>>>()?;
    if tunnels.len() > 8 || servers.len() > 16 {
        return invalid("at most 8 tunnels and 16 servers");
    }
    Ok(KillSwitch { name: name.into(), lan, tunnels, servers })
}

impl KillSwitch {
    /// Rule ids and rules, the ones that let something out first, the one that blocks the rest last.
    fn rules(&self) -> Vec<(String, Rule)> {
        let make = |what: &str, about: &str, action: &str| {
            Rule::plain(format!("VPN Kill Switch ({}): {what}", self.name).chars().take(80).collect(), "VPN Kill Switch", about, "out", action)
        };
        let mut out: Vec<(String, Rule)> = Vec::new();
        for (i, t) in self.tunnels.iter().enumerate() {
            let r = make(&format!("tunnel {t}"), "Allow outgoing traffic through VPN tunnel interface.", "allow");
            out.push((format!("killswitch-iface-{i}"), Rule { interface: t.clone(), ..r }));
        }
        for (i, (addr, port, proto)) in self.servers.iter().enumerate() {
            let r = make("server", "Allow connecting to the VPN server endpoint.", "allow");
            let r = Rule { remote_addresses: vec![addr.clone()], remote_ports: port.clone(), protocol: proto.clone(), ..r };
            out.push((format!("killswitch-ep-{i}"), r));
        }
        let r = make("DHCP", "Allow DHCP lease requests.", "allow");
        let r = Rule { protocol: "udp".into(), local_ports: "68".into(), remote_ports: "67".into(), ..r };
        out.push(("killswitch-dhcp4".into(), r));
        if self.lan {
            for (id, what, list) in [("killswitch-lan4", "local network", LAN4), ("killswitch-lan6", "local network IPv6", LAN6)] {
                let r = make(what, "Allow the local network.", "allow");
                out.push((id.into(), Rule { remote_addresses: list.iter().map(|a| a.to_string()).collect(), ..r }));
            }
        }
        out.push(("killswitch-deny".into(), make("block outside VPN", "Block all outgoing traffic outside the VPN tunnel.", "deny")));
        out
    }

    fn json(&self, was_enabled: bool) -> Value {
        let servers: Vec<String> = self
            .servers
            .iter()
            .map(|(a, p, t)| {
                let host = if a.contains(':') && !p.is_empty() { format!("[{a}]") } else { a.clone() };
                let port = if p.is_empty() { String::new() } else { format!(":{p}") };
                format!("{host}{port}{}", if t == "any" { String::new() } else { format!("/{t}") })
            })
            .collect();
        json!({
            "active": true, "was_enabled": was_enabled, "vpn_name": self.name, "allow_lan": self.lan,
            "interfaces": self.tunnels, "endpoints": servers,
        })
    }
}

/// A checked policy file.
struct Policy {
    rules: Vec<Rule>,
    block: Vec<&'static str>,
    logging: &'static str,
    enabled: bool,
}

fn check_policy(text: &str) -> Result<Policy> {
    let v: Value = Some(text).filter(|t| t.len() <= 4 << 20).and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null);
    if v["format"] != POLICY {
        return invalid("not an NFUA Firewall policy file");
    }
    let Some(list) = v["rules"].as_array().filter(|l| l.len() <= 500) else {
        return invalid("the policy has no rule list (or more than 500 rules)");
    };
    let rules = list
        .iter()
        .map(|r| check_rule(r.as_object().ok_or_else(|| HelperError::invalid("a rule of the policy is damaged"))?))
        .collect::<Result<Vec<_>>>()?;
    let logging = v.get("logging").map_or(Some("low"), Value::as_str);
    let logging = LEVELS.iter().find(|l| logging == Some(**l)).ok_or_else(|| HelperError::invalid("the policy has a wrong log level"))?;
    let block = PROFILES.iter().copied().filter(|p| v["block_all"][p] == true).collect();
    Ok(Policy { rules, block, logging, enabled: v["enabled"] == true })
}

/// `51413/tcp|51413/udp`. A profile always names its ports: an empty entry would open all of them.
fn check_profile_ports(raw: &str) -> Result<String> {
    let parts: Vec<&str> = raw.split('|').collect();
    if parts.len() > 15 {
        return invalid("at most 15 port entries in one profile");
    }
    let one = |p: &&str| {
        let p = p.replace(' ', "");
        match p.split_once('/') {
            Some((n, proto @ ("tcp" | "udp"))) => match safety::check_ports(n, proto)? {
                n if n.is_empty() => invalid("a profile names its ports: an empty or 'any' port is not allowed"),
                n => Ok(format!("{n}/{proto}")),
            },
            _ => invalid("profile ports look like 51413/tcp|51413/udp"),
        }
    };
    Ok(parts.iter().map(one).collect::<Result<Vec<_>>>()?.join("|"))
}

// ---------------------------------------------------------------------------------------------
// The record
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct State {
    version: u32,
    networks: BTreeMap<String, String>,
    rules: BTreeMap<String, Rule>,
    /// Rule ids as the window lists them.
    order: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kill_switch: Option<Value>,
}

impl Default for State {
    fn default() -> Self {
        Self { version: 1, networks: BTreeMap::new(), rules: BTreeMap::new(), order: Vec::new(), kill_switch: None }
    }
}

impl State {
    fn insert(&mut self, id: &str, rule: Rule, first: bool) {
        self.order.retain(|i| i != id);
        self.order.insert(if first { 0 } else { self.order.len() }, id.into());
        self.rules.insert(id.into(), rule);
    }

    fn new_id(&self, r: &Rule) -> String {
        let seed = format!("{}|{}|{}", r.name, store::unix_now_f64(), std::process::id());
        let base = format!("r{}", &sha256_hex(seed.as_bytes())[..10]);
        (0..).map(|n| if n == 0 { base.clone() } else { format!("{base}-{n}") }).find(|i| !self.rules.contains_key(i)).unwrap_or(base)
    }

    fn block_all(&self) -> Value {
        PROFILES.iter().map(|p| (p.to_string(), json!(self.rules.get(&format!("block-all-{p}")).is_some_and(|r| r.enabled)))).collect::<Map<_, _>>().into()
    }

    fn kill_switch(&self) -> Value {
        let k = self.kill_switch.as_ref().filter(|k| k["active"] == true);
        let get = |key: &str, other: Value| k.and_then(|k| k.get(key).cloned()).unwrap_or(other);
        json!({
            "active": k.is_some(), "allow_lan": get("allow_lan", json!(true)), "vpn_name": get("vpn_name", json!("")),
            "interfaces": get("interfaces", json!([])), "endpoints": get("endpoints", json!([])),
            "was_enabled": get("was_enabled", json!(false)),
        })
    }
}

/// `KEY=value` files (`ufw.conf`, `/etc/default/ufw`).
fn read_kv(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches(['"', '\'']).to_string()))
        .collect()
}

/// What `ufw` always lets in: a part of the line, the name shown, protocol, local and remote port.
const BUILTIN: &[(&str, &str, &str, &str, &str)] = &[
    ("-i lo -j ACCEPT", "Loopback (this PC to itself)", "any", "", ""),
    ("--ctstate RELATED,ESTABLISHED -j ACCEPT", "Replies to connections this PC started", "any", "", ""),
    ("--icmp-type destination-unreachable -j ACCEPT", "ICMP Destination Unreachable", "ICMPv4", "", ""),
    ("--icmp-type time-exceeded -j ACCEPT", "ICMP Time Exceeded", "ICMPv4", "", ""),
    ("--icmp-type parameter-problem -j ACCEPT", "ICMP Parameter Problem", "ICMPv4", "", ""),
    ("--icmp-type echo-request -j ACCEPT", "File and Printer Sharing (Echo Request - ICMPv4-In)", "ICMPv4", "", ""),
    ("-p udp --sport 67 --dport 68 -j ACCEPT", "DHCP client (DHCP-In)", "UDP", "68", "67"),
    ("-d 224.0.0.251 --dport 5353 -j ACCEPT", "mDNS (UDP-In)", "UDP", "5353", ""),
    ("-d 239.255.255.250 --dport 1900 -j ACCEPT", "SSDP / UPnP discovery (UDP-In)", "UDP", "1900", ""),
    ("--icmpv6-type ", "", "ICMPv6", "", ""),
    ("--sport 547 ", "DHCPv6 client (DHCPV6-In)", "UDP", "546", "547"),
    ("-d ff02::fb --dport 5353 -j ACCEPT", "mDNS (UDP-In, IPv6)", "UDP", "5353", ""),
    ("-d ff02::f --dport 1900 -j ACCEPT", "SSDP / UPnP discovery (UDP-In, IPv6)", "UDP", "1900", ""),
];

/// An application profile of `ufw`.
#[derive(Debug, Clone)]
struct Profile {
    name: String,
    file: PathBuf,
    fields: BTreeMap<String, String>,
}

impl Profile {
    fn get<'a>(&'a self, key: &str, other: &'a str) -> &'a str {
        self.fields.get(key).map(String::as_str).unwrap_or(other)
    }
    fn file_name(&self) -> &str {
        self.file.file_name().and_then(|n| n.to_str()).unwrap_or("")
    }
    fn ours(&self) -> bool {
        self.file_name().starts_with(OWN_PROFILES)
    }
}

pub struct Firewall {
    cfg: Config,
    runner: Arc<dyn Runner>,
    /// `ufw` was told to change something since the last copy of its files was made.
    touched: AtomicBool,
}

/// Every file of `ufw` and of this helper, with its content (`None` = absent), and whether it was on.
struct Snapshot {
    files: BTreeMap<PathBuf, Option<Vec<u8>>>,
    on: bool,
}

impl Firewall {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner, touched: AtomicBool::new(false) }
    }

    fn state_dir(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir)
    }

    // --- ufw

    /// Run `ufw`. `fine` = messages of a failure that is none.
    fn ufw_or(&self, words: &[&str], fine: &[&str]) -> Result<String> {
        if !matches!(words.first(), Some(&"status" | &"show")) {
            self.touched.store(true, Ordering::Relaxed);
        }
        let out = self.runner.run(Tool::Ufw, words).map_err(HelperError::failed)?;
        let msg = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
        if fine.iter().any(|f| msg.contains(f)) || (out.ok && !msg.starts_with("ERROR")) {
            Ok(out.stdout)
        } else {
            Err(HelperError::failed(format!("ufw: {}", out.why())))
        }
    }

    fn ufw(&self, words: &[&str]) -> Result<String> {
        self.ufw_or(words, &[])
    }

    fn found(&self) -> Result<Vec<Found>> {
        let mut out = Vec::new();
        for (f, family) in [("/etc/ufw/user.rules", 4), ("/etc/ufw/user6.rules", 6)] {
            let text = read_optional(&self.cfg.path(f)).map_err(|e| HelperError::failed(format!("{f}: {e}")))?;
            parse_tuples(&text.unwrap_or_default(), family, &mut out);
        }
        Ok(out)
    }

    /// Blocking rules go on top, so an older rule cannot let the traffic in first.
    fn add_spec(&self, s: &Spec, first: bool) -> Result<()> {
        let top = (first || s.action == "deny" || s.action == "reject") && !self.found()?.is_empty();
        let said = match self.ufw(&s.words(if top { "prepend" } else { "" })) {
            // Nothing of this IP version is there yet: added, it is on top anyway.
            Err(e) if top && e.message.to_lowercase().contains("position") => self.ufw(&s.words(""))?,
            other => other?,
        };
        if said.contains("Skipping") && !said.contains("existing") {
            return Err(HelperError::failed(format!("ufw: {}", said.trim())));
        }
        Ok(())
    }

    fn drop_spec(&self, s: &Spec) -> Result<()> {
        self.ufw_or(&s.words("delete"), &["non-existent", "Could not delete"]).map(drop)
    }

    // --- reading

    fn conf(&self, path: &str) -> Result<HashMap<String, String>> {
        read_optional(&self.cfg.path(path))
            .map(|t| read_kv(&t.unwrap_or_default()))
            .map_err(|e| HelperError::failed(format!("{path}: {e}")))
    }

    fn is_on(&self) -> Result<bool> {
        Ok(self.conf(UFW_CONF)?.get("ENABLED").is_some_and(|v| v == "yes"))
    }

    /// A record that cannot be read is never replaced: it says which rules belong to what.
    fn load(&self) -> Result<State> {
        let f = self.state_dir().join("state.json");
        let bad = |e: String| HelperError::failed(format!("the record of the firewall rules is damaged ({}): {e}", f.display()));
        let Some(text) = read_optional(&f).map_err(|e| bad(e.to_string()))? else { return Ok(State::default()) };
        let mut s: State = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
        s.order.retain(|i| s.rules.contains_key(i));
        let missing: Vec<String> = s.rules.keys().filter(|i| !s.order.contains(i)).cloned().collect();
        s.order.extend(missing);
        Ok(s)
    }

    fn save(&self, s: &State) -> Result<()> {
        let dir = self.state_dir();
        let text = serde_json::to_string_pretty(s).map_err(|e| HelperError::failed(e.to_string()))? + "\n";
        store::ensure_dir(&dir, 0o755)
            .and_then(|()| store::write_atomic(&dir.join("state.json"), text.as_bytes(), 0o644))
            .map_err(|e| HelperError::failed(format!("the firewall rules could not be recorded: {e}")))
    }

    fn networks(&self, s: &State) -> Networks {
        let here = safety::list(&self.cfg.path("/sys/class/net"))
            .iter()
            .filter_map(|p| {
                let name = p.file_name()?.to_str().filter(|n| *n != "lo")?;
                let state = std::fs::read_to_string(p.join("operstate")).unwrap_or_else(|_| "unknown".into());
                Some((name.to_string(), state.trim().to_string()))
            })
            .collect();
        Networks { here, types: s.networks.clone() }
    }

    fn profiles(&self) -> Vec<Profile> {
        let mut out: Vec<Profile> = Vec::new();
        for file in safety::list(&self.cfg.path(APPS)) {
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let mut here = false;
            for l in text.lines().map(str::trim).filter(|l| !l.starts_with(['#', ';'])) {
                if let Some(name) = l.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                    out.push(Profile { name: name.into(), file: file.clone(), fields: BTreeMap::new() });
                    here = true;
                } else if let (Some((k, v)), Some(p), true) = (l.split_once('='), out.last_mut(), here) {
                    p.fields.insert(k.trim().to_lowercase(), v.trim().into());
                }
            }
        }
        out
    }

    /// A rule for a profile needs that profile.
    fn known_app(&self, r: &Rule) -> Result<()> {
        if r.app.is_empty() || self.profiles().iter().any(|p| p.name == r.app) {
            Ok(())
        } else {
            invalid(format!("no ufw application profile is called {:?}", brief(&r.app)))
        }
    }

    fn builtin(&self) -> Vec<Value> {
        let (mut out, mut seen) = (Vec::new(), BTreeSet::new());
        for (name, family) in [("before.rules", 4), ("before6.rules", 6)] {
            let text = std::fs::read_to_string(self.cfg.path(&format!("/etc/ufw/{name}"))).unwrap_or_default();
            for l in text.lines().filter(|l| l.starts_with("-A ufw-before-input") && l.contains("-j ACCEPT")) {
                let hit = BUILTIN.iter().find(|b| l.contains(b.0));
                let title = match hit {
                    Some(b) if b.1.is_empty() => {
                        let kind = l.split(b.0).nth(1).and_then(|r| r.split(' ').next()).unwrap_or("");
                        format!("ICMPv6 {}", kind.replace('-', " "))
                    }
                    Some(b) => b.1.to_string(),
                    None => format!("before.rules: {}", l.trim_start_matches("-A ufw-before-input ")),
                };
                let (proto, here, there) = hit.map_or(("any", "", ""), |b| (b.2, b.3, b.4));
                let own = if proto.contains("ICMP") || title.contains("IPv6") { family } else { 0 };
                if seen.insert((title.clone(), own)) {
                    out.push(json!({
                        "name": title, "protocol": proto, "local_ports": here, "remote_ports": there, "family": family,
                        "file": name, "raw": l,
                    }));
                }
            }
        }
        out
    }

    fn state(&self) -> Result<Value> {
        let s = self.load()?;
        let (conf, dflt, net) = (self.conf(UFW_CONF)?, self.conf(UFW_DEFAULTS)?, self.networks(&s));
        let found = self.found()?;
        let keys: Vec<String> = found.iter().map(Found::key).collect();
        let (mut owned, mut rules) = (BTreeSet::new(), Vec::new());
        for id in &s.order {
            let r = &s.rules[id];
            let mut applied: Vec<String> = r.applied.iter().map(Spec::key).collect();
            let mut want: Vec<String> = if r.enabled { r.specs(&net).iter().map(Spec::key).collect() } else { vec![] };
            let missing = applied.iter().any(|k| !keys.contains(k));
            let place = keys.iter().position(|k| applied.contains(k)).map_or(-1, |p| p as i64);
            applied.sort();
            want.sort();
            let status = match r.enabled {
                false => "disabled",
                _ if want.is_empty() => "waiting",
                _ if missing => "missing",
                _ if want != applied => "stale",
                _ => "active",
            };
            let mut v = json!(r);
            if let Some(m) = v.as_object_mut() {
                m.remove("applied");
            }
            v["id"] = json!(id);
            v["origin"] = json!("nfua-firewall");
            v["status"] = json!(status);
            v["ufw_count"] = json!(r.applied.len());
            v["position"] = json!(place);
            rules.push(v);
            owned.extend(applied);
        }
        for (at, f) in found.iter().enumerate().filter(|(i, _)| !owned.contains(&keys[*i])) {
            let mut v = json!(f.rule(&net));
            if let Some(m) = v.as_object_mut() {
                m.remove("applied");
            }
            v["id"] = json!(f.id());
            v["origin"] = json!("ufw");
            v["status"] = json!("active");
            v["ufw_count"] = json!(1);
            v["position"] = json!(at);
            v["families"] = json!(f.families);
            v["route"] = json!(f.route);
            rules.push(v);
        }
        let live = match self.ufw(&["status"]) {
            Err(e) => format!("unknown: {}", e.message),
            Ok(t) => match t.lines().next().unwrap_or("") {
                l if l.contains("inactive") => "inactive".into(),
                l if l.contains("active") => "active".into(),
                l => l.into(),
            },
        };
        let policy = |key: &str, other: &str| dflt.get(key).map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| other.into());
        let networks: Vec<Value> =
            net.here.iter().map(|(n, st)| json!({"name": n, "state": st, "category": net.category(n)})).collect();
        let profiles: Vec<Value> = self
            .profiles()
            .iter()
            .map(|p| json!({
                "name": p.name, "title": p.get("title", &p.name), "description": p.get("description", ""),
                "ports": p.get("ports", ""), "file": p.file_name(), "ours": p.ours(), "lan_only": lan_only(&p.name),
            }))
            .collect();
        Ok(json!({
            "service": env!("CARGO_PKG_VERSION"),
            "enabled": conf.get("ENABLED").is_some_and(|v| v == "yes"),
            "status": live,
            "logging": conf.get("LOGLEVEL").cloned().unwrap_or_else(|| "low".into()),
            "defaults": {
                "incoming": policy("DEFAULT_INPUT_POLICY", "drop"),
                "outgoing": policy("DEFAULT_OUTPUT_POLICY", "accept"),
                "routed": policy("DEFAULT_FORWARD_POLICY", "drop"),
            },
            "ipv6": dflt.get("IPV6").is_none_or(|v| v == "yes"),
            "networks": networks, "categories": net.all(), "rules": rules, "builtin": self.builtin(),
            "profiles": profiles, "block_all": s.block_all(), "kill_switch": s.kill_switch(),
        }))
    }

    fn export(&self) -> Result<Value> {
        let s = self.state()?;
        let rules: Vec<Value> = s["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["route"] != true && !PROTECTED.iter().any(|p| r["id"].as_str().unwrap_or("").starts_with(p)))
            .map(|r| FIELDS.iter().map(|k| (k.to_string(), r[*k].clone())).collect::<Map<_, _>>().into())
            .collect();
        let (d, t) = store::local_time(store::unix_now());
        Ok(json!({
            "format": POLICY, "version": 1, "exported": format!("{d}T{t}"), "enabled": s["enabled"],
            "logging": s["logging"], "defaults": s["defaults"], "networks": s["categories"],
            "block_all": s["block_all"], "rules": rules,
        }))
    }

    fn ruleset(&self) -> String {
        let part = |w: &[&str]| self.ufw(w).unwrap_or_else(|e| format!("ufw {}: {}", w.join(" "), e.message));
        [part(&["status", "verbose"]), part(&["show", "added"]), part(&["show", "raw"])].map(|t| t.trim().to_string()).join("\n\n")
    }

    // --- a change, all of it or none

    /// Everything a reset or a rule can change.
    fn own_files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = safety::list(&self.cfg.path("/etc/ufw"))
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "rules") && p.is_file())
            .collect();
        v.extend([self.cfg.path(UFW_CONF), self.cfg.path(UFW_DEFAULTS), self.state_dir().join("state.json")]);
        v
    }

    fn snapshot(&self) -> Result<Snapshot> {
        let mut files = BTreeMap::new();
        for p in self.own_files() {
            let old = match std::fs::read(&p) {
                Ok(b) => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(HelperError::failed(format!("{}: {e}", p.display()))),
            };
            files.insert(p, old);
        }
        Ok(Snapshot { files, on: self.is_on()? })
    }

    /// Every file back byte for byte, then `ufw` loads them. Says what came of it.
    fn roll_back(&self, s: &Snapshot) -> String {
        let mut bad = Vec::new();
        for p in self.own_files().iter().chain(s.files.keys()).collect::<BTreeSet<_>>() {
            let old = s.files.get(p).cloned().flatten();
            if std::fs::read(p).ok() == old {
                continue;
            }
            bad.extend(store::apply(&[store::Change { path: p.clone(), content: old }]).err().map(|e| e.message));
        }
        bad.extend(self.ufw(if s.on { &["--force", "enable"] } else { &["disable"] }).err().map(|e| e.message));
        if bad.is_empty() {
            "the old rules are back".into()
        } else {
            format!("putting the old rules back failed in part: {}", bad.join("; "))
        }
    }

    fn change<T>(&self, work: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut s = self.load()?;
        let before = self.snapshot()?;
        self.touched.store(false, Ordering::Relaxed);
        let result = work(&mut s).and_then(|v| self.save(&s).map(|()| v));
        result.map_err(|e| {
            if !self.touched.load(Ordering::Relaxed) {
                return e;
            }
            let after = self.roll_back(&before);
            HelperError::new(e.kind, format!("{} ({after})", e.message))
        })
    }

    /// Make the `ufw` rules of an entry.
    fn apply(&self, s: &mut State, id: &str, first: bool) -> Result<()> {
        let net = self.networks(s);
        let Some(r) = s.rules.get_mut(id) else { return Ok(()) };
        r.applied = if r.enabled { r.specs(&net) } else { vec![] };
        r.applied.iter().try_for_each(|spec| self.add_spec(spec, first))
    }

    /// Remove the `ufw` rules of an entry, except those another entry needs too.
    fn unapply(&self, s: &mut State, id: &str) -> Result<()> {
        let shared: BTreeSet<String> =
            s.rules.iter().filter(|(i, r)| *i != id && r.enabled).flat_map(|(_, r)| r.applied.iter().map(Spec::key)).collect();
        let Some(r) = s.rules.get_mut(id) else { return Ok(()) };
        std::mem::take(&mut r.applied).iter().filter(|x| !shared.contains(&x.key())).try_for_each(|x| self.drop_spec(x))
    }

    /// A rule of the user must not be the same `ufw` rule as one of a switch: removing it would open the
    /// switch.
    fn check_alias(&self, s: &State, r: &Rule) -> Result<()> {
        let net = self.networks(s);
        let held: BTreeSet<String> = s
            .rules
            .iter()
            .filter(|(id, _)| PROTECTED.iter().any(|p| id.starts_with(p)))
            .flat_map(|(_, r)| r.applied.iter().cloned().chain(if r.enabled { r.specs(&net) } else { vec![] }))
            .map(|x| x.key())
            .collect();
        if r.specs(&net).iter().any(|x| held.contains(&x.key())) {
            return invalid("this rule is the same as one of a built-in switch (Block all or VPN Kill Switch)");
        }
        Ok(())
    }

    fn foreign(&self, s: &State) -> Result<Vec<Found>> {
        let owned: BTreeSet<String> = s.rules.values().flat_map(|r| r.applied.iter().map(Spec::key)).collect();
        Ok(self.found()?.into_iter().filter(|f| !owned.contains(&f.key())).collect())
    }

    /// The entry of an id. A rule made with the `ufw` command becomes an entry first.
    fn resolve(&self, s: &mut State, id: &str) -> Result<String> {
        if PROTECTED.iter().any(|p| id.starts_with(p)) {
            return invalid("this rule belongs to a built-in switch; use the switch instead");
        }
        if s.rules.contains_key(id) {
            return Ok(id.into());
        }
        let Some(f) = self.foreign(s)?.into_iter().find(|f| f.id() == id) else {
            return invalid("this rule does not exist any more");
        };
        if f.route {
            return invalid("routed rules are shown only; change them with the ufw command");
        }
        let mut r = f.rule(&self.networks(s));
        r.applied = vec![f.spec];
        let new = s.new_id(&r);
        s.insert(&new, r, false);
        Ok(new)
    }

    fn add(&self, s: &mut State, r: &Rule) -> Result<String> {
        self.known_app(r)?;
        self.check_alias(s, r)?;
        let id = s.new_id(r);
        s.insert(&id, r.clone(), false);
        self.apply(s, &id, false)?;
        Ok(id)
    }

    fn update(&self, s: &mut State, id: &str, r: &Rule) -> Result<String> {
        self.known_app(r)?;
        let id = self.resolve(s, id)?;
        self.check_alias(s, r)?;
        self.unapply(s, &id)?;
        s.rules.insert(id.clone(), r.clone());
        self.apply(s, &id, false)?;
        Ok(id)
    }

    fn switch_rules(&self, s: &mut State, ids: &[String], on: bool) -> Result<()> {
        for id in ids {
            let id = self.resolve(s, id)?;
            if on {
                self.check_alias(s, &s.rules[&id].clone())?;
            }
            self.unapply(s, &id)?;
            s.rules.entry(id.clone()).and_modify(|r| r.enabled = on);
            self.apply(s, &id, false)?;
        }
        Ok(())
    }

    fn delete(&self, s: &mut State, ids: &[String]) -> Result<()> {
        // Look all of them up first: an unknown id deletes nothing.
        let found = ids.iter().map(|i| self.resolve(s, i)).collect::<Result<Vec<_>>>()?;
        for id in found {
            self.unapply(s, &id)?;
            s.rules.remove(&id);
            s.order.retain(|i| *i != id);
        }
        Ok(())
    }

    // --- allowed apps

    /// Own IPv4 networks of the connected interfaces of these types.
    fn lan(&self, net: &Networks, profiles: &[String]) -> Result<Vec<String>> {
        let o = self.runner.run(Tool::Ip, &["-j", "-4", "addr"]).map_err(HelperError::failed)?;
        let v: Value = serde_json::from_str(&o.stdout).ok().filter(|_| o.ok).unwrap_or(Value::Null);
        let mut out = Vec::new();
        for link in v.as_array().into_iter().flatten() {
            let name = link["ifname"].as_str().unwrap_or("");
            let up = net.here.iter().any(|(n, st)| n == name && st == "up");
            if !up || !profiles.iter().any(|p| p == net.category(name)) {
                continue;
            }
            for a in link["addr_info"].as_array().into_iter().flatten() {
                let text = format!("{}/{}", a["local"].as_str().unwrap_or(""), a["prefixlen"].as_u64().unwrap_or(99));
                out.extend(safety::check_address(&text).ok().flatten().filter(|n| !out.contains(n)));
            }
        }
        Ok(out)
    }

    /// Entries that are "this app is allowed in", and nothing more special.
    fn app_rules(s: &State, name: &str) -> Vec<String> {
        s.order
            .iter()
            .filter(|id| {
                let r = &s.rules[*id];
                r.app == name
                    && (r.direction.as_str(), r.action.as_str()) == ("in", "allow")
                    && r.local_addresses.is_empty()
                    && r.interface.is_empty()
                    && (r.remote_addresses.is_empty() || (lan_only(name) && r.remote_addresses.iter().all(|a| is_private(a))))
            })
            .cloned()
            .collect()
    }

    fn allow_app(&self, s: &mut State, name: &str, profiles: &[String]) -> Result<()> {
        let Some(app) = self.profiles().into_iter().find(|p| p.name == name) else {
            return invalid(format!("no application profile {:?}", brief(name)));
        };
        let (lan, mut from) = (lan_only(name), Vec::new());
        if lan && !profiles.is_empty() {
            from = self.lan(&self.networks(s), profiles)?;
            if from.is_empty() {
                return invalid(format!("{name} is allowed only from the local network, and no {} network is connected", profiles.join(" or ")));
            }
        }
        for f in self.foreign(s)? {
            let x = &f.spec;
            let plain = x.src.is_empty() && x.dst.is_empty() && !f.route;
            if x.app == name && x.direction == "in" && x.action == "allow" && plain {
                self.drop_spec(x)?;
            }
        }
        let mut mine = Self::app_rules(s, name);
        if mine.is_empty() {
            if profiles.is_empty() {
                return Ok(());
            }
            let title = Some(app.get("title", name)).filter(|t| check_name(t).is_ok()).unwrap_or(name);
            let r = Rule { app: name.into(), ..Rule::plain(title.into(), "Allowed apps", "", "in", "allow") };
            let id = s.new_id(&r);
            s.insert(&id, r, false);
            mine.push(id);
        }
        for (n, id) in mine.iter().enumerate() {
            self.unapply(s, id)?;
            if let Some(r) = s.rules.get_mut(id) {
                r.enabled = n == 0 && !profiles.is_empty();
                if r.enabled {
                    r.profiles = profiles.to_vec();
                    if lan {
                        r.remote_addresses = from.clone();
                    }
                }
            }
            self.apply(s, id, false)?;
        }
        Ok(())
    }

    fn allowed(&self, s: &mut State, key: &str, profiles: &[String]) -> Result<()> {
        match key.split_once(':') {
            Some(("app", name)) => self.allow_app(s, name, profiles),
            Some(("rule", id)) => {
                let id = self.resolve(s, id)?;
                let mut r = s.rules[&id].clone();
                r.enabled = !profiles.is_empty();
                if r.enabled {
                    r.profiles = profiles.to_vec();
                    self.check_alias(s, &r)?;
                }
                self.unapply(s, &id)?;
                r.applied = vec![];
                s.rules.insert(id.clone(), r);
                self.apply(s, &id, false)
            }
            _ => invalid("not an entry of the list of allowed apps"),
        }
    }

    fn file_sharing(&self) -> Result<bool> {
        let s = self.load()?;
        Ok(SHARING.iter().all(|name| {
            Self::app_rules(&s, name).iter().any(|id| {
                let r = &s.rules[id];
                r.enabled && !r.applied.is_empty() && r.profiles.iter().any(|p| p == "private")
            })
        }))
    }

    // --- switches

    fn block_all(&self, s: &mut State, profile: &str, on: bool) -> Result<()> {
        let id = format!("block-all-{profile}");
        if s.rules.contains_key(&id) {
            self.unapply(s, &id)?;
            s.rules.remove(&id);
            s.order.retain(|i| *i != id);
        }
        if on {
            let label = if profile == "private" { "Private networks" } else { "Guest or public networks" };
            let about = "Turn on or off: block all incoming connections, including those in the list of allowed apps.";
            let name = format!("Block all incoming connections ({label})");
            let r = Rule { profiles: vec![profile.into()], ..Rule::plain(name, "NFUA Firewall", about, "in", "deny") };
            s.insert(&id, r, true);
            self.apply(s, &id, true)?;
        }
        Ok(())
    }

    /// Make the rules that depend on the type of a network again.
    fn set_category(&self, s: &mut State, iface: &str, category: &str) -> Result<()> {
        s.networks.insert(iface.into(), category.into());
        for id in s.order.clone() {
            let r = &s.rules[&id];
            let every = PROFILES.iter().all(|p| r.profiles.iter().any(|x| x == p)) || !r.interface.is_empty();
            if !r.enabled || id.starts_with("killswitch-") || (every && !r.applied.is_empty()) {
                continue;
            }
            self.unapply(s, &id)?;
            self.apply(s, &id, id.starts_with("block-all-"))?;
        }
        Ok(())
    }

    fn kill_switch(&self, s: &mut State, want: Option<&KillSwitch>) -> Result<()> {
        for id in s.order.clone().iter().filter(|i| i.starts_with("killswitch-")) {
            self.unapply(s, id)?;
            s.rules.remove(id);
        }
        s.order.retain(|i| !i.starts_with("killswitch-"));
        let before = s.kill_switch.take().filter(|k| k["active"] == true);
        let was_on = before.as_ref().map(|k| k["was_enabled"] == true);
        let Some(k) = want else {
            // It switched the firewall on, so it switches it off again.
            return if was_on == Some(false) { self.ufw(&["disable"]).map(drop) } else { Ok(()) };
        };
        let was_on = was_on.map_or_else(|| self.is_on(), Ok)?;
        // Each one goes on top of the last: the blocking rule first, so the others end up above it.
        for (id, r) in k.rules().into_iter().rev() {
            s.insert(&id, r, true);
            self.apply(s, &id, true)?;
        }
        s.kill_switch = Some(k.json(was_on));
        if !self.is_on()? {
            self.ufw(&["--force", "enable"])?;
        }
        Ok(())
    }

    fn set_defaults(&self, want: &[(&'static str, String)]) -> Result<()> {
        want.iter().try_for_each(|(dir, policy)| self.ufw(&["default", policy, dir]).map(drop))
    }

    /// The rules as a policy file and as byte copies. Returns the path of the policy file.
    fn backup(&self, why: &str) -> Result<String> {
        let files: Vec<PathBuf> = self.own_files().into_iter().filter(|p| p.exists()).collect();
        store::backup(&self.state_dir(), "firewall", &files)?;
        let name = format!("{}-{why}.json", store::local_stamp(store::unix_now()));
        let text = serde_json::to_string_pretty(&self.export()?).unwrap_or_default() + "\n";
        store::write_atomic(&self.state_dir().join("backups").join(&name), text.as_bytes(), 0o600)
            .map_err(|e| HelperError::failed(format!("the backup could not be made: {e}")))?;
        Ok(format!("/var/lib/{}/backups/{name}", INFO.state_dir))
    }

    /// Two resets in one second would give two backups of `ufw` the same name.
    fn reset(&self) -> Result<()> {
        match self.ufw(&["--force", "reset"]) {
            Err(e) if e.message.contains("already exists") => {
                std::thread::sleep(std::time::Duration::from_millis(1100));
                self.ufw(&["--force", "reset"]).map(drop)
            }
            other => other.map(drop),
        }
    }

    fn restore_defaults(&self) -> Result<String> {
        let kept = self.backup("before-restore-defaults")?;
        self.change(|s| {
            self.reset()?;
            *s = State { networks: std::mem::take(&mut s.networks), ..State::default() };
            Ok(())
        })?;
        Ok(kept)
    }

    fn import(&self, p: &Policy) -> Result<String> {
        p.rules.iter().try_for_each(|r| self.known_app(r))?;
        let kept = self.backup("before-import")?;
        self.change(|s| {
            self.reset()?;
            *s = State { networks: std::mem::take(&mut s.networks), ..State::default() };
            for r in &p.rules {
                self.add(s, r)?;
            }
            for profile in &p.block {
                self.block_all(s, profile, true)?;
            }
            self.ufw(&["logging", p.logging])?;
            if p.enabled {
                self.ufw(&["--force", "enable"])?;
            }
            Ok(())
        })?;
        Ok(kept)
    }

    /// Change the ports of one of this system's own profiles, and the rules that use it.
    fn set_profile(&self, name: &str, ports: &str) -> Result<()> {
        let Some(p) = self.profiles().into_iter().find(|p| p.name == name && p.ours()) else {
            return invalid(format!("only the profiles this system installed ({OWN_PROFILES}*) can be changed"));
        };
        let old = std::fs::read_to_string(&p.file).map_err(|e| HelperError::failed(e.to_string()))?;
        let (mut here, mut done) = (false, false);
        let new: String = old
            .split_inclusive('\n')
            .map(|l| {
                let t = l.trim();
                if t.starts_with('[') {
                    here = t == format!("[{name}]");
                }
                if here && t.split_once('=').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("ports")) {
                    done = true;
                    return format!("ports={ports}\n");
                }
                l.to_string()
            })
            .collect();
        if !done {
            return invalid("this profile has no ports to change");
        }
        let written = store::apply(&[store::Change::write(p.file, new)])?;
        let load = || self.ufw_or(&["app", "update", name], &["Skipped"]);
        load().map(drop).map_err(|e| {
            let e = store::undo(&written, e.message);
            let _ = load();
            e
        })
    }
}

/// A local address or network.
fn is_private(a: &str) -> bool {
    let host = a.split('/').next().unwrap_or("");
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v)) => v.is_private() || v.is_link_local() || v == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v)) => (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => false,
    }
}

fn shown(r: &Rule) -> Value {
    json!({
        "name": r.name, "direction": r.direction, "action": r.action, "protocol": r.protocol, "app": r.app,
        "local_ports": r.local_ports, "remote_ports": r.remote_ports, "local_addresses": r.local_addresses,
        "remote_addresses": r.remote_addresses, "profiles": r.profiles, "interface": r.interface, "enabled": r.enabled,
    })
}

fn check_ids(ids: &[String]) -> Result<()> {
    if (1..=200).contains(&ids.len()) { Ok(()) } else { invalid("1 to 200 rules can be changed at once") }
}

fn check_profile(p: &str) -> Result<()> {
    if PROFILES.contains(&p) { Ok(()) } else { invalid("a network type is private or public") }
}

impl Service for Firewall {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        type Fields = HashMap<String, OwnedValue>;
        let read = |run: Box<dyn FnOnce() -> Result<Reply> + Send>| Prepared::new(Access::Read(READ), json!({}), move |_| run());
        let empty = |_| Reply::Empty;
        Ok(match method {
            "GetState" => read(Box::new(move || self.state().map(|v| Reply::Text(v.to_string())))),
            "GetRuleset" => read(Box::new(move || Ok(Reply::Text(self.ruleset())))),
            "ExportPolicy" => read(Box::new(move || {
                self.export().map(|v| Reply::Text(serde_json::to_string_pretty(&v).unwrap_or_default()))
            })),
            "GetFileSharing" => read(Box::new(move || self.file_sharing().map(Reply::Bool))),
            "GetVpnKillSwitch" => read(Box::new(move || Ok(Reply::Text(self.load()?.kill_switch().to_string())))),
            "AddRule" => {
                let rule = check_rule(&plain(args::<(Fields,)>(body)?.0))?;
                Prepared::new(Access::Change(CHANGE), shown(&rule), move |_| {
                    self.change(|s| self.add(s, &rule)).map(Reply::Text)
                })
            }
            "UpdateRule" => {
                let (id, raw): (String, Fields) = args(body)?;
                let rule = check_rule(&plain(raw))?;
                Prepared::new(Access::Change(CHANGE), json!({"id": brief(&id), "new": shown(&rule)}), move |_| {
                    self.change(|s| self.update(s, &id, &rule)).map(Reply::Text)
                })
            }
            "SetRulesEnabled" => {
                let (ids, on): (Vec<String>, bool) = args(body)?;
                check_ids(&ids)?;
                let log = json!({"ids": ids.iter().map(|i| brief(i)).collect::<Vec<_>>(), "enabled": on});
                Prepared::new(Access::Change(CHANGE), log, move |_| {
                    self.change(|s| self.switch_rules(s, &ids, on)).map(empty)
                })
            }
            "DeleteRules" | "DeleteRule" => {
                let ids = if method == "DeleteRule" { vec![args::<(String,)>(body)?.0] } else { args::<(Vec<String>,)>(body)?.0 };
                check_ids(&ids)?;
                let log = json!({"ids": ids.iter().map(|i| brief(i)).collect::<Vec<_>>()});
                Prepared::new(Access::Change(CHANGE), log, move |_| self.change(|s| self.delete(s, &ids)).map(empty))
            }
            "SetAllowedApp" => {
                let (key, private, public): (String, bool, bool) = args(body)?;
                let on = [("private", private), ("public", public)];
                let profiles: Vec<String> = on.iter().filter(|p| p.1).map(|p| p.0.to_string()).collect();
                let log = json!({"key": key.chars().take(100).collect::<String>(), "profiles": profiles});
                Prepared::new(Access::Change(CHANGE), log, move |_| {
                    self.change(|s| self.allowed(s, &key, &profiles)).map(empty)
                })
            }
            "SetFileSharing" => {
                let (on,): (bool,) = args(body)?;
                Prepared::new(Access::Change(CHANGE), json!({"on": on}), move |_| {
                    let profiles: Vec<String> = if on { vec!["private".into()] } else { vec![] };
                    self.change(|s| SHARING.iter().try_for_each(|n| self.allow_app(s, n, &profiles))).map(empty)
                })
            }
            "SetNetworkCategory" => {
                let (iface, category): (String, String) = args(body)?;
                safety::check_iface(&iface)?;
                check_profile(&category)?;
                Prepared::new(Access::Change(CHANGE), json!({"iface": iface, "category": category}), move |_| {
                    self.change(|s| self.set_category(s, &iface, &category)).map(empty)
                })
            }
            "SetLogging" => {
                let (level,): (String,) = args(body)?;
                if !LEVELS.contains(&level.as_str()) {
                    return invalid(format!("the log level must be one of: {}", LEVELS.join(", ")));
                }
                Prepared::new(Access::Change(CHANGE), json!({"level": level}), move |_| {
                    self.ufw(&["logging", &level]).map(|_| Reply::Empty)
                })
            }
            "UpdateAppProfile" => {
                let (name, ports): (String, String) = args(body)?;
                let ports = check_profile_ports(&ports)?;
                // The name becomes a word for ufw.
                check_name(&name)?;
                Prepared::new(Access::Change(CHANGE), json!({"name": name, "ports": ports}), move |_| {
                    self.set_profile(&name, &ports).map(empty)
                })
            }
            "SetEnabled" => {
                let (on, raw): (bool, Vec<Fields>) = args(body)?;
                if raw.len() > 50 || (!on && !raw.is_empty()) {
                    return invalid("rules can only be added (at most 50) while turning the firewall on");
                }
                let rules = raw.into_iter().map(|r| check_rule(&plain(r))).collect::<Result<Vec<_>>>()?;
                let log = json!({"on": on, "add_first": rules.iter().map(shown).collect::<Vec<_>>()});
                Prepared::new(Access::Change(SWITCH), log, move |_| {
                    self.change(|s| {
                        for r in &rules {
                            self.add(s, r)?;
                        }
                        self.ufw(if on { &["--force", "enable"] } else { &["disable"] }).map(|_| Reply::Empty)
                    })
                })
            }
            "SetBlockAll" => {
                let (profile, on): (String, bool) = args(body)?;
                check_profile(&profile)?;
                Prepared::new(Access::Change(SWITCH), json!({"profile": profile, "on": on}), move |_| {
                    self.change(|s| self.block_all(s, &profile, on)).map(empty)
                })
            }
            "SetVpnKillSwitch" => {
                let (on, raw): (bool, Fields) = args(body)?;
                let want = if on { Some(check_kill_switch(&plain(raw))?) } else { None };
                let log = want.as_ref().map_or(json!({"on": false}), |k| k.json(false));
                Prepared::new(Access::Change(SWITCH), log, move |_| {
                    self.change(|s| self.kill_switch(s, want.as_ref())).map(empty)
                })
            }
            "SetDefaults" => {
                let (i, o, r): (String, String, String) = args(body)?;
                let mut want = Vec::new();
                for (dir, v) in [("incoming", i), ("outgoing", o), ("routed", r)] {
                    match v.as_str() {
                        "" => {}
                        "allow" | "deny" | "reject" => want.push((dir, v)),
                        _ => return invalid("a default must be allow, deny, reject, or empty to keep it"),
                    }
                }
                if want.is_empty() {
                    return invalid("no default was given");
                }
                let log: Map<String, Value> = want.iter().map(|(d, v)| (d.to_string(), json!(v))).collect();
                Prepared::new(Access::Change(SWITCH), Value::Object(log), move |_| {
                    self.change(|_| self.set_defaults(&want)).map(empty)
                })
            }
            "RestoreDefaults" => Prepared::new(Access::Change(SWITCH), json!({}), move |_| self.restore_defaults().map(Reply::Text)),
            "ImportPolicy" => {
                let policy = check_policy(&args::<(String,)>(body)?.0)?;
                let log = json!({"rules": policy.rules.len(), "enabled": policy.enabled, "block_all": policy.block});
                Prepared::new(Access::Change(SWITCH), log, move |_| self.import(&policy).map(Reply::Text))
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
#[path = "firewall_tests.rs"]
mod tests;
