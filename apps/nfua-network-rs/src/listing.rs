//! Read-only CLI output: `--list [--json]` and `--plan WHAT ... [--json]` (`listing.py` parity).

use crate::actions;
use crate::consts as K;
use crate::ipconf;
use crate::model::{self, Device, NetworkSnapshot, ProfileSummary};
use crate::proxy;
use crate::regdomain;
use crate::wifi;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;

fn dev_json(d: &Device) -> Value {
    let mut dhcp4 = serde_json::Map::new();
    for k in [
        "dhcp_lease_time",
        "expiry",
        "dhcp_server_identifier",
        "domain_name",
        "ip_address",
        "routers",
    ] {
        if let Some(v) = d.dhcp4.get(k) {
            dhcp4.insert(k.to_string(), json!(v));
        }
    }
    let mut obj = json!({
        "iface": d.iface,
        "kind": d.kind,
        "state": d.state,
        "driver": d.driver,
        "hw": d.hw,
        "managed": d.managed,
        "autoconnect": d.autoconnect,
        "disabled": d.disabled,
        "connection_id": d.connection_id,
        "uuid": d.uuid,
        "speed": d.speed,
        "duplex": d.duplex,
        "carrier": d.carrier,
        "mtu": d.mtu,
        "description": d.description,
        "primary": d.primary,
        "ip4": d.ip4,
        "ip6": d.ip6,
        "stats": d.stats,
        "age": d.age,
        "state_text": model::device_state_text(d),
        "dhcp4": dhcp4,
    });
    if let Some(ref ut) = d.usb_tether {
        obj["usb_tether"] = json!(ut);
    }
    if d.kind == "wifi" {
        let nets: Vec<Value> = d
            .networks
            .iter()
            .map(|n| {
                json!({
                    "ssid": n.ssid,
                    "strength": n.strength,
                    "bars": n.bars,
                    "security": n.security,
                    "band": n.band,
                    "connected": n.connected,
                    "saved": n.saved,
                })
            })
            .collect();
        obj["networks"] = json!(nets);
    }
    obj
}

fn prof_json(p: &ProfileSummary) -> Value {
    let mut obj = json!({
        "id": p.id,
        "uuid": p.uuid,
        "kind": p.kind,
        "interface": p.interface,
        "autoconnect": p.autoconnect,
        "metered": p.metered,
        "ipv4": p.ipv4,
        "ipv6": p.ipv6,
        "ssid": p.ssid,
        "hidden": p.hidden,
        "security": p.security,
    });
    if p.kind == "wifi" {
        obj["powersave"] = json!(wifi::powersave_word(p.powersave));
    }
    if p.kind == "vpn" || p.kind == "wireguard" {
        obj["vpn_kind"] = json!(p.vpn_kind);
        obj["dns_leak"] = json!(p.dns_leak);
        obj["allow_lan"] = json!(p.allow_lan);
    }
    obj
}

pub fn as_json(snap: &NetworkSnapshot) -> Value {
    let primary = snap
        .devices
        .iter()
        .find(|d| d.primary)
        .map(|d| d.iface.as_str());
    let mut out = json!({
        "running": snap.running,
        "error": snap.error,
        "version": snap.version,
        "connectivity": K::connectivity_word(snap.connectivity),
        "airplane_mode": if snap.running { Some(actions::airplane_on(snap)) } else { None },
        "wifi": snap.wireless,
        "mobile_broadband": snap.wwan,
        "primary": primary,
        "devices": snap.devices.iter().map(dev_json).collect::<Vec<_>>(),
        "profiles": snap.profiles.iter().map(prof_json).collect::<Vec<_>>(),
        "checkpoints": snap.checkpoints.len(),
    });
    if snap.devices.iter().any(|d| d.kind == "wifi") {
        out["regdomain"] = json!(regdomain::read());
    }
    out
}

pub fn as_text(snap: &NetworkSnapshot) -> String {
    if !snap.running {
        return format!(
            "NetworkManager: {}",
            snap.error.as_deref().unwrap_or("not running")
        );
    }
    let mut lines = vec![format!(
        "NetworkManager {}, {}; Wi-Fi {}, airplane mode {}",
        snap.version,
        K::connectivity_word(snap.connectivity),
        if snap.wireless.enabled { "on" } else { "off" },
        if actions::airplane_on(snap) { "on" } else { "off" }
    )];
    for d in model::visible_devices(snap, true) {
        let sp = model::speed_text(d.speed);
        let sp_str = if sp.is_empty() {
            String::new()
        } else {
            format!(", {sp}")
        };
        let prim_str = if d.primary { " (primary)" } else { "" };
        lines.push(format!(
            "{:<12} {:<10} {}{}{}",
            d.iface,
            K::kind_word(&d.kind),
            model::device_state_text(d),
            sp_str,
            prim_str
        ));
        for (a, p) in &d.ip4.addresses {
            let gw = if d.ip4.gateway.is_empty() {
                "-"
            } else {
                &d.ip4.gateway
            };
            let dns = if d.ip4.dns.is_empty() {
                "-".to_string()
            } else {
                d.ip4.dns.join(", ")
            };
            lines.push(format!("    IPv4 {a}/{p}  gateway {gw}  DNS {dns}"));
        }
        for (a, p) in &d.ip6.addresses {
            lines.push(format!("    IPv6 {a}/{p}"));
        }
    }
    if snap.devices.iter().any(|d| d.kind == "wifi") {
        lines.push(format!(
            "Wi-Fi country (regulatory domain): {}",
            regdomain::summary(&regdomain::read())
        ));
    }
    lines.push("Profiles:".to_string());
    for p in &snap.profiles {
        let (a4, d4) = ipconf::summary(&p.ipv4, 4);
        let ac = if p.autoconnect {
            ""
        } else {
            ", manual connect"
        };
        lines.push(format!(
            "    {:<28} {:<9} IPv4 {}, DNS {}{}",
            p.id, p.kind, a4, d4, ac
        ));
    }
    lines.join("\n")
}

fn parse_onoff(v: &str) -> Result<bool, String> {
    match v {
        "on" | "yes" | "true" | "1" => Ok(true),
        "off" | "no" | "false" | "0" => Ok(false),
        other => Err(format!("say on or off, not {other:?}")),
    }
}

fn parse_kv(args: &[String]) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    for a in args {
        let Some((k, v)) = a.split_once('=') else {
            return Err(format!("expected key=value, got {a:?}"));
        };
        out.insert(k.trim().to_string(), v.trim().to_string());
    }
    Ok(out)
}

pub fn plan(snap: &NetworkSnapshot, words: &[String]) -> Result<Value, String> {
    if words.is_empty() {
        return Err("what to plan? (ipv4, ipv6, rename, metered, autoconnect, disable, enable, disconnect, airplane, wifi, wifi-connect, forget, powersave, reset, hotspot, vpn-import, proxy)".to_string());
    }
    let what = words[0].as_str();
    let rest = &words[1..];
    match what {
        "ipv4" | "ipv6" => {
            let prof_key = rest.first().ok_or("which connection profile?")?;
            let prof = model::find_profile(snap, prof_key)
                .ok_or_else(|| format!("no connection profile {prof_key:?}"))?;
            let fam = if what == "ipv4" { 4 } else { 6 };
            let old_ip = if fam == 4 { &prof.ipv4 } else { &prof.ipv6 };
            let mut form = ipconf::form_of(old_ip);
            let mut kv = parse_kv(&rest[1..])?;
            if let Some(m) = kv.remove("method") {
                if !matches!(m.as_str(), "auto" | "manual" | "disabled") {
                    return Err("method is auto, manual or disabled".into());
                }
                form.enabled = m != "disabled";
                form.auto = m == "auto";
                form.method_other.clear();
            }
            if let Some(addr_s) = kv.remove("address") {
                let mut addrs = Vec::new();
                for item in addr_s.split(',') {
                    let Some((a, p_s)) = item.split_once('/') else {
                        return Err(format!("address needs a prefix: {item}/24"));
                    };
                    let p = if fam == 4 {
                        ipconf::parse_mask(p_s)?
                    } else {
                        ipconf::parse_prefix6(p_s)?
                    };
                    addrs.push((a.to_string(), p));
                }
                form.addresses = addrs;
                form.auto = false;
            }
            if let Some(gw) = kv.remove("gateway") {
                form.gateway = if gw == "none" { String::new() } else { gw };
            }
            if let Some(d) = kv.remove("dns") {
                if d == "auto" {
                    form.dns_auto = true;
                    form.dns.clear();
                } else {
                    form.dns_auto = false;
                    form.dns = d
                        .split(',')
                        .filter(|x| !x.is_empty())
                        .map(|x| x.to_string())
                        .collect();
                    form.dns_also_auto = false;
                }
            }
            if let Some(s) = kv.remove("search") {
                form.search = s
                    .split(',')
                    .filter(|x| !x.is_empty())
                    .map(|x| x.to_string())
                    .collect();
            }
            if let Some(m) = kv.remove("metric") {
                form.metric = if m == "auto" {
                    -1
                } else {
                    m.parse::<i64>()
                        .map_err(|_| "metric must be a number or auto".to_string())?
                };
            }
            if !kv.is_empty() {
                let mut keys: Vec<_> = kv.keys().cloned().collect();
                keys.sort();
                return Err(format!("unknown setting(s): {}", keys.join(", ")));
            }
            let probs = ipconf::check(&form, fam);
            if !ipconf::errors(&probs).is_empty() {
                return Ok(json!({
                    "what": what,
                    "written": false,
                    "refused": true,
                    "problems": probs,
                }));
            }
            let dev = model::device_of_profile(snap, &prof.path);
            let (tier, why, described) =
                ipconf::ip_change_tier(&prof.id, &prof.path, old_ip, &form, fam, dev);
            Ok(json!({
                "what": what,
                "written": false,
                "profile": prof.id,
                "uuid": prof.uuid,
                "tier": tier,
                "why": why,
                "problems": probs,
                "described": described,
            }))
        }
        "rename" => {
            let prof_key = rest.first().ok_or("which connection profile?")?;
            let prof = model::find_profile(snap, prof_key)
                .ok_or_else(|| format!("no connection profile {prof_key:?}"))?;
            let new_name = rest
                .get(1)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or("the new name is missing")?;
            Ok(json!({
                "what": "rename",
                "written": false,
                "profile": prof.id,
                "tier": "none",
                "why": format!("The change does not interrupt the connection \"{}\".", prof.id),
                "described": [["Name", prof.id, new_name]],
            }))
        }
        "metered" | "autoconnect" => {
            let prof_key = rest.first().ok_or("which connection profile?")?;
            let prof = model::find_profile(snap, prof_key)
                .ok_or_else(|| format!("no connection profile {prof_key:?}"))?;
            let on = parse_onoff(rest.get(1).map(|s| s.as_str()).unwrap_or(""))?;
            Ok(json!({
                "what": what,
                "written": false,
                "profile": prof.id,
                "tier": "none",
                "why": format!("The change does not interrupt the connection \"{}\".", prof.id),
                "described": [[what, "", if on { "on" } else { "off" }]],
            }))
        }
        "forget" => {
            let prof_key = rest.first().ok_or("which connection profile?")?;
            let prof = model::find_profile(snap, prof_key)
                .ok_or_else(|| format!("no connection profile {prof_key:?}"))?;
            let dev = model::device_of_profile(snap, &prof.path);
            let tier = if dev
                .map(|d| d.connection.as_deref() == Some(prof.path.as_str()) && d.primary)
                .unwrap_or(false)
            {
                "red"
            } else {
                "none"
            };
            Ok(json!({
                "what": "forget",
                "written": false,
                "profile": prof.id,
                "tier": tier,
                "why": format!("The saved connection \"{}\" is deleted (a copy without its key is kept).", prof.id),
            }))
        }
        "powersave" => {
            let prof_key = rest.first().ok_or("which Wi-Fi connection profile?")?;
            let prof = model::find_profile(snap, prof_key)
                .ok_or_else(|| format!("no connection profile {prof_key:?}"))?;
            if prof.kind != "wifi" {
                return Err(format!(
                    "power saving is a Wi-Fi setting; {:?} is not a Wi-Fi connection",
                    prof.id
                ));
            }
            let val = wifi::powersave_of_word(rest.get(1).map(|s| s.as_str()).unwrap_or(""))
                .ok_or("powersave PROFILE default|ignore|off|on")?;
            let root = env::var("NFUA_NETWORK_NMCONF").unwrap_or_default();
            let (dflt, src) = wifi::powersave_default(&root);
            let same = prof.powersave == val;
            Ok(json!({
                "what": "powersave",
                "written": false,
                "tier": "none",
                "profile": prof.id,
                "value": wifi::powersave_word(val),
                "was": wifi::powersave_word(prof.powersave),
                "system_default": wifi::powersave_word(dflt),
                "system_default_file": src,
                "why": if same { format!("Nothing changes: it is {} already.", wifi::powersave_word(val)) } else { wifi::POWERSAVE_WHEN.to_string() },
                "writes": if same { Vec::<String>::new() } else { vec![format!("Update2(802-11-wireless.powersave = {val}, to disk)")] },
            }))
        }
        "disable" | "enable" | "disconnect" => {
            let iface = rest.first().map(|s| s.as_str()).unwrap_or("");
            let dev = model::find_device(snap, iface)
                .ok_or_else(|| format!("no adapter {iface:?}"))?;
            match what {
                "disable" => {
                    let (tier, why) = actions::disable_tier(dev);
                    Ok(json!({
                        "what": "disable",
                        "written": false,
                        "adapter": dev.iface,
                        "tier": tier,
                        "why": if why.is_empty() { "The adapter stops connecting until it is enabled.".to_string() } else { why },
                        "writes": ["Device.Autoconnect = false", "Device.Disconnect()"],
                    }))
                }
                "enable" => Ok(json!({
                    "what": "enable",
                    "written": false,
                    "adapter": dev.iface,
                    "tier": "none",
                    "why": "The adapter connects again.",
                    "writes": ["Device.Autoconnect = true", "ActivateConnection(best profile)"],
                })),
                _ => {
                    let (tier, why) = actions::disable_tier(dev);
                    Ok(json!({
                        "what": "disconnect",
                        "written": false,
                        "adapter": dev.iface,
                        "tier": tier,
                        "why": if why.is_empty() { "The connection ends.".to_string() } else { why },
                        "writes": ["DeactivateConnection(active)"],
                    }))
                }
            }
        }
        "airplane" | "wifi" => {
            let on = parse_onoff(rest.first().map(|s| s.as_str()).unwrap_or(""))?;
            if what == "airplane" {
                let (tier, why) = if on {
                    actions::airplane_tier(snap)
                } else {
                    ("none", String::new())
                };
                Ok(json!({
                    "what": "airplane",
                    "written": false,
                    "tier": tier,
                    "why": if !why.is_empty() { why } else if on { "Every radio goes off.".into() } else { "The radios come back on as they were.".into() },
                    "writes": if on {
                        vec!["save the radios' state (the shell's airplane snapshot)", "rfkill block all", "WirelessEnabled = false", "WwanEnabled = false"]
                    } else {
                        vec!["rfkill unblock: the radios that were on (all without a snapshot)", "WirelessEnabled / WwanEnabled = true where they were on"]
                    },
                }))
            } else {
                let prim = snap.devices.iter().find(|d| d.primary);
                let red = !on && prim.map(|d| d.kind == "wifi").unwrap_or(false);
                Ok(json!({
                    "what": "wifi",
                    "written": false,
                    "tier": if red { "red" } else { "none" },
                    "why": format!("Wi-Fi goes {}.", if on { "on" } else { "off" }),
                    "writes": [format!("WirelessEnabled = {}", on)],
                }))
            }
        }
        "reset" => {
            let pl = actions::reset_plan(snap);
            Ok(json!({
                "what": "reset",
                "written": false,
                "tier": "red",
                "why": "Every saved connection is deleted and fresh automatic ones are made; the connection drops for a moment. A copy is saved first and a 60 second countdown can put it all back.",
                "steps": pl.steps,
                "delete": pl.delete.iter().map(|p| &p.id).collect::<Vec<_>>(),
                "fresh": pl.fresh.iter().map(|d| &d.iface).collect::<Vec<_>>(),
                "confirm_word": actions::RESET_WORD,
                "passwords": pl.passwords,
                "passwords_text": actions::passwords_text(&pl.passwords),
            }))
        }
        "hotspot" => {
            let on = parse_onoff(rest.first().map(|s| s.as_str()).unwrap_or(""))?;
            let mut kv = parse_kv(&rest[1..])?;
            let band_raw = kv.remove("band").unwrap_or_else(|| "any".to_string());
            let band = match band_raw.as_str() {
                "any" => "",
                "2.4" => "bg",
                "5" => "a",
                _ => {
                    return Err("hotspot on|off [name=NAME] [band=any|2.4|5] (a password is never taken here)".into())
                }
            };
            if let Some(name) = kv.remove("name") {
                if let Some((_, bad)) = wifi::check_hotspot(&name, "", band, true) {
                    return Err(bad);
                }
            }
            let st = actions::hotspot_state(snap);
            if !on {
                return Ok(json!({
                    "what": "hotspot",
                    "written": false,
                    "tier": "none",
                    "why": if st.on { "The hotspot goes off." } else { "The hotspot is off already." },
                    "writes": if st.on { vec!["DeactivateConnection(hotspot)"] } else { vec![] },
                }));
            }
            if !st.why.is_empty() {
                return Ok(json!({
                    "what": "hotspot",
                    "written": false,
                    "refused": true,
                    "problems": [{"field": "hotspot", "text": st.why, "level": "error"}],
                }));
            }
            let (tier, why) = actions::hotspot_tier(snap);
            Ok(json!({
                "what": "hotspot",
                "written": false,
                "tier": tier,
                "why": if why.is_empty() { "The hotspot comes on; other devices can join it.".to_string() } else { why },
                "share_from": st.share_from.map(|d| d.iface),
            }))
        }
        "proxy" => {
            let mut kv = parse_kv(rest)?;
            let mut cfg = proxy::read();
            if let Some(m) = kv.remove("mode") {
                cfg.mode = m;
            }
            let mut port_raw = None;
            if let Some(a) = kv.remove("address") {
                let Some((h, p)) = a.rsplit_once(':') else {
                    return Err("address is HOST:PORT, for example proxy.example:3128".into());
                };
                if h.is_empty() {
                    return Err("address is HOST:PORT, for example proxy.example:3128".into());
                }
                cfg.host = h.to_string();
                cfg.port = p.parse::<u16>().unwrap_or(0);
                port_raw = Some(p.to_string());
            }
            if let Some(s) = kv.remove("script") {
                cfg.script = s;
            }
            if let Some(b) = kv.remove("bypass") {
                cfg.bypass = b
                    .split(',')
                    .filter(|x| !x.is_empty())
                    .map(|x| x.to_string())
                    .collect();
            }
            if let Some(l) = kv.remove("local") {
                cfg.bypass_local = parse_onoff(&l)?;
            }
            if !kv.is_empty() {
                let mut ks: Vec<_> = kv.keys().cloned().collect();
                ks.sort();
                return Err(format!("unknown setting(s): {}", ks.join(", ")));
            }
            let probs = proxy::check(&cfg, port_raw.as_deref());
            if !probs.is_empty() {
                let pj: Vec<Value> = probs
                    .into_iter()
                    .map(|(f, t)| json!({"field": f, "text": t, "level": "error"}))
                    .collect();
                return Ok(json!({
                    "what": "proxy",
                    "written": false,
                    "refused": true,
                    "problems": pj,
                }));
            }
            let pl = proxy::plan(&cfg);
            Ok(json!({
                "what": "proxy",
                "written": false,
                "tier": if cfg.mode != "none" { "yellow" } else { "none" },
                "why": "A wrong proxy stops web pages and downloads; the old settings are saved first.",
                "described": pl.changes,
                "env_file": pl.env_file,
                "env_text": pl.env_text,
                "next_sign_in": pl.next_sign_in,
            }))
        }
        "wifi-connect" => {
            let ssid = rest.first().ok_or("which network (SSID)?")?;
            if let Some(bad) = wifi::check_ssid(ssid) {
                return Err(bad);
            }
            let saved = snap
                .profiles
                .iter()
                .find(|p| p.kind == "wifi" && p.ssid.as_deref() == Some(ssid.as_str()));
            if let Some(p) = saved {
                Ok(json!({
                    "what": "wifi-connect",
                    "written": false,
                    "tier": "none",
                    "why": format!("The saved connection \"{}\" is used.", p.id),
                    "writes": ["ActivateConnection"],
                }))
            } else {
                Ok(json!({
                    "what": "wifi-connect",
                    "written": false,
                    "tier": "none",
                    "why": "A new connection is saved and started.",
                    "writes": ["AddAndActivateConnection"],
                }))
            }
        }
        "vpn-killswitch" => {
            let on = parse_onoff(rest.first().map(|s| s.as_str()).unwrap_or(""))?;
            Ok(json!({
                "what": "vpn-killswitch",
                "written": false,
                "tier": if on { "red" } else { "none" },
                "why": if on {
                    "All outgoing traffic outside the VPN tunnel is blocked by NFUA Firewall. If the VPN disconnects, Internet stops until Kill Switch is turned off."
                } else {
                    "VPN Kill Switch rules are removed and the firewall returns to its prior state."
                },
                "writes": [format!("io.github.nfuaos.Firewall1.SetVpnKillSwitch({on})")],
            }))
        }
        other => Err(format!("unknown plan {other:?}")),
    }
}

pub fn plan_text(p: &Value) -> String {
    if p.get("refused").and_then(|v| v.as_bool()).unwrap_or(false) {
        let mut lines = vec!["Not possible:".to_string()];
        if let Some(arr) = p.get("problems").and_then(|v| v.as_array()) {
            for item in arr {
                if item.get("level").and_then(|v| v.as_str()) == Some("error") {
                    let f = item.get("field").and_then(|v| v.as_str()).unwrap_or("");
                    let t = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    lines.push(format!("  {f}: {t}"));
                }
            }
        }
        return lines.join("\n");
    }
    let mut lines = vec![format!(
        "Plan (nothing written): {}",
        p.get("what").and_then(|v| v.as_str()).unwrap_or("")
    )];
    let tier = p.get("tier").and_then(|v| v.as_str()).unwrap_or("none");
    let why = p.get("why").and_then(|v| v.as_str()).unwrap_or("");
    if tier != "none" {
        lines.push(format!("Warning ({tier}): {why}"));
    } else if !why.is_empty() {
        lines.push(why.to_string());
    }
    if let Some(arr) = p.get("described").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(t) = item.as_array() {
                if t.len() >= 3 {
                    lines.push(format!(
                        "  {}: {} -> {}",
                        t[0].as_str().unwrap_or(""),
                        t[1].as_str().unwrap_or(""),
                        t[2].as_str().unwrap_or("")
                    ));
                }
            }
        }
    }
    if let Some(arr) = p.get("writes").and_then(|v| v.as_array()) {
        for w in arr {
            if let Some(s) = w.as_str() {
                lines.push(format!("  would call: {s}"));
            }
        }
    }
    if let Some(arr) = p.get("steps").and_then(|v| v.as_array()) {
        for s in arr {
            if let Some(st) = s.as_str() {
                lines.push(format!("  - {st}"));
            }
        }
    }
    if let Some(pw) = p.get("passwords_text").and_then(|v| v.as_str()) {
        if !pw.is_empty() {
            lines.push(format!("  {pw}"));
        }
    }
    lines.join("\n")
}
