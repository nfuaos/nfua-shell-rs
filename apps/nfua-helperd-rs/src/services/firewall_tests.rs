use super::*;
use crate::testing::{fail, ok, refusals, snapshot, temp_root, Bench, MockRunner, TempRoot};

type Fields = HashMap<&'static str, ZValue<'static>>;
const RULES: [&str; 2] = ["/etc/ufw/user.rules", "/etc/ufw/user6.rules"];

/// What `ufw` would write for a command: one line per file it belongs in.
fn tuple(words: &[&str]) -> [String; 2] {
    let get = |k: &str, from: usize| words[from..].iter().position(|w| *w == k).map(|i| words[from + i + 1]);
    let to = words.iter().position(|w| *w == "to").unwrap();
    let (src, dst) = (get("from", 0).unwrap(), words[to + 1]);
    let sport = get("port", 0).filter(|_| words[..to].contains(&"port")).unwrap_or("any");
    let dport = get("port", to).unwrap_or("any");
    let place = get("on", 0).map_or(words[1].to_string(), |i| format!("{}_{i}", words[1]));
    let app = get("app", to).map(|a| format!(" {} -", a.replace(' ', "%20"))).unwrap_or_default();
    let dport = if app.is_empty() { dport } else { "445" };
    let proto = if app.is_empty() { get("proto", 0).unwrap_or("any") } else { "tcp" };
    let line = |any: &str, v6: bool| {
        let a = |x: &str| if x == "any" { any.to_string() } else { x.to_string() };
        if [src, dst].iter().any(|x| *x != "any" && x.contains(':') != v6) {
            return String::new();
        }
        format!("### tuple ### {} {proto} {dport} {} {sport} {}{app} {place}", words[0], a(dst), a(src))
    };
    [line("0.0.0.0/0", false), line("::/0", true)]
}

/// A `ufw` that keeps its files below the fake root; `broken` makes one command fail.
fn fake_ufw(r: &TempRoot, broken: &'static str) -> Arc<MockRunner> {
    let at = |f: &str| r.path(f);
    let (files, conf) = (RULES.map(at), r.path(UFW_CONF));
    MockRunner::new(move |tool, a| {
        if tool == Tool::Ip {
            return ok(r#"[{"ifname": "lan0", "addr_info": [{"local": "10.1.2.3", "prefixlen": 24}]},
                {"ifname": "wan0", "addr_info": [{"local": "203.0.113.5", "prefixlen": 24}]}]"#);
        }
        assert_eq!(tool, Tool::Ufw);
        if !broken.is_empty() && a.join(" ").contains(broken) {
            return fail("ERROR: broken");
        }
        let read = |f: &PathBuf| std::fs::read_to_string(f).unwrap_or_default();
        let set_on = |v: &str| {
            let t = read(&conf);
            let old = if t.contains("ENABLED=yes") { "ENABLED=yes" } else { "ENABLED=no" };
            std::fs::write(&conf, t.replace(old, &format!("ENABLED={v}"))).unwrap();
        };
        match a {
            ["status"] => return ok(if read(&conf).contains("ENABLED=yes") { "Status: active\n" } else { "Status: inactive\n" }),
            ["--force", "enable"] => set_on("yes"),
            ["disable"] => set_on("no"),
            ["--force", "reset"] => {
                files.iter().for_each(|f| std::fs::write(f, "").unwrap());
                set_on("no");
            }
            ["status" | "show" | "logging" | "default" | "app", ..] => {}
            [first, ..] => {
                let words = if ["prepend", "delete"].contains(first) { &a[1..] } else { a };
                let comment = words.iter().position(|w| *w == "comment").map(|i| words[i + 1]);
                let hex: String = comment.unwrap_or("").bytes().map(|b| format!("{b:02x}")).collect();
                let mut gone = 0;
                for (f, t) in files.iter().zip(tuple(words)).filter(|(_, t)| !t.is_empty()) {
                    let old = read(f);
                    let mut l: Vec<&str> = old.lines().filter(|l| l.split(" comment=").next() != Some(&t)).collect();
                    gone += old.lines().count() - l.len();
                    let new = if hex.is_empty() { t.clone() } else { format!("{t} comment={hex}") };
                    match *first {
                        "delete" => {}
                        "prepend" => l.insert(0, &new),
                        _ => l.push(&new),
                    }
                    std::fs::write(f, l.join("\n") + "\n").unwrap();
                }
                if *first == "delete" && gone == 0 {
                    return fail("Could not delete non-existent rule");
                }
            }
            [] => panic!("no words"),
        }
        ok("")
    })
}

struct Rig {
    r: TempRoot,
    b: Bench,
    run: Arc<MockRunner>,
}

fn rig_on(r: TempRoot, broken: &'static str) -> Rig {
    let run = fake_ufw(&r, broken);
    let b = Bench::new(&r.config(), Arc::new(Firewall::new(r.config(), run.clone())));
    Rig { r, b, run }
}

fn rig(tag: &str, broken: &'static str) -> Rig {
    let r = temp_root(tag);
    r.write(UFW_CONF, "# x\nENABLED=yes\nLOGLEVEL=low\n");
    r.write(UFW_DEFAULTS, "IPV6=yes\nDEFAULT_INPUT_POLICY=\"DROP\"\nDEFAULT_OUTPUT_POLICY=\"ACCEPT\"\n");
    RULES.iter().for_each(|f| r.write(f, ""));
    for (n, st) in [("lan0", "up"), ("wan0", "up"), ("lo", "unknown")] {
        r.write(&format!("/sys/class/net/{n}/operstate"), st);
    }
    r.write(&format!("{APPS}/nfua-fw-sharing"), "[File and Printer Sharing]\ntitle=File sharing\nports=445/tcp\n\n[Network Discovery]\nports=3702/udp\n");
    r.write(&format!("{APPS}/nfua-fw-web"), "# x\n[Web]\ntitle=Web server\ndescription=d\nports=80/tcp\n[Other]\nports=1/tcp\n");
    r.write(&format!("{APPS}/foreign"), "[Foreign]\nports=22/tcp\n");
    rig_on(r, broken)
}

impl Rig {
    fn state(&self) -> Value {
        self.b.json("GetState", &())
    }
    fn rules(&self) -> Vec<Value> {
        self.state()["rules"].as_array().unwrap().clone()
    }
    fn ufw4(&self) -> String {
        self.r.read(RULES[0])
    }
    fn private(&self) {
        self.b.call("SetNetworkCategory", &("lan0", "private")).unwrap();
    }
}

fn web() -> Fields {
    Fields::from([
        ("name", "Web server".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "80,443".into()),
        ("remote_addresses", "10.1.2.3/8".into()),
        ("profiles", vec!["private", "public"].into()),
        ("group", "Servers".into()),
    ])
}

#[test]
fn add_list_switch_and_delete_a_rule() {
    let g = rig("fw-add", "");
    let id = g.b.text("AddRule", &(web(),));
    assert!(g.run.lines().contains(
        &"Ufw allow in proto tcp from 10.0.0.0/8 to any port 80,443 comment Web server".to_string()
    ));
    let (st, rules) = (g.state(), g.rules());
    let r = &rules[0];
    assert_eq!((r["id"].as_str(), r["status"].as_str(), r["group"].as_str()), (Some(id.as_str()), Some("active"), Some("Servers")));
    assert_eq!((&r["local_ports"], &r["remote_addresses"][0]), (&json!("80,443"), &json!("10.0.0.0/8")));
    assert_eq!((&st["enabled"], &st["status"], &st["logging"]), (&json!(true), &json!("active"), &json!("low")));
    assert_eq!(st["defaults"], json!({"incoming": "drop", "outgoing": "accept", "routed": "drop"}));
    assert_eq!(st["categories"], json!({"lan0": "public", "wan0": "public"}));
    g.b.call("SetRulesEnabled", &(vec![id.as_str()], false)).unwrap();
    assert_eq!((g.rules()[0]["status"].as_str(), g.ufw4().trim()), (Some("disabled"), ""));
    g.b.call("SetRulesEnabled", &(vec![id.as_str()], true)).unwrap();
    assert_eq!(g.rules()[0]["status"], "active");
    let mut f = web();
    f.insert("local_ports", "8080".into());
    f.insert("name", "Renamed".into());
    assert_eq!(g.b.text("UpdateRule", &(id.as_str(), f)), id);
    assert_eq!((g.rules().len(), &g.rules()[0]["name"]), (1, &json!("Renamed")));
    g.b.call("DeleteRules", &(vec![id.as_str()],)).unwrap();
    assert!(g.rules().is_empty() && g.ufw4().trim().is_empty());
    assert_eq!(g.b.error("DeleteRule", &(id,)), "Invalid");
    assert!(g.r.read("/var/lib/nfua-firewall/changes.log").contains("Web server"));
}

#[test]
fn bad_rules_never_reach_ufw_or_polkit() {
    let g = rig("fw-bad", "");
    let bad: &[(&'static str, ZValue<'static>)] = &[
        ("name", "x' ; id".into()), ("name", "--force".into()), ("name", 5i32.into()), ("name", "a\nb".into()),
        ("protocol", "tcp from any".into()), ("local_ports", "22 to any".into()),
        ("remote_addresses", "any to any".into()), ("remote_addresses", 5u32.into()), ("interface", "any".into()),
        ("action", "delete".into()), ("direction", "both".into()), ("profiles", vec!["domain"].into()),
        ("profiles", Vec::<&str>::new().into()), ("app", "Web".into()), ("program", "relative".into()),
        ("local_addresses", "fe80::1".into()), ("enabled", "yes".into()), ("surprise", "x".into()),
        ("description", "x".repeat(401).into()),
    ];
    for (k, v) in bad {
        let mut f = web();
        f.insert(k, v.try_clone().unwrap());
        assert_eq!(g.b.error("AddRule", &(f,)), "Invalid", "{k}={v:?}");
    }
    assert!(g.run.lines().is_empty() && g.b.auth.asked.lock().unwrap().is_empty());
    // An unknown profile is found out before ufw is asked to change anything.
    assert_eq!(g.b.error("AddRule", &(Fields::from([("name", "x".into()), ("app", "None".into())]),)), "Invalid");
    assert!(g.run.lines().is_empty());
}

#[test]
fn rules_follow_the_type_of_their_networks() {
    let g = rig("fw-cat", "");
    let mut f = web();
    f.insert("profiles", vec!["private"].into());
    g.b.text("AddRule", &(f,));
    // No private network is here: nothing is opened.
    assert_eq!((g.rules()[0]["status"].as_str(), g.ufw4().trim()), (Some("waiting"), ""));
    g.private();
    assert!(g.ufw4().contains(" in_lan0") && !g.ufw4().contains("wan0"));
    assert_eq!(g.state()["categories"]["lan0"], "private");
    g.b.call("SetNetworkCategory", &("lan0", "public")).unwrap();
    assert_eq!(g.ufw4().trim(), "");
    for (i, c) in [("any", "private"), ("lan0", "home"), ("a b", "private"), ("", "private")] {
        assert_eq!(g.b.error("SetNetworkCategory", &(i, c)), "Invalid");
    }
}

#[test]
fn several_addresses_and_protocols_become_several_ufw_rules() {
    let g = rig("fw-many", "");
    let mut f = web();
    f.insert("protocol", "any".into());
    f.insert("remote_addresses", vec!["10.0.0.1", "fe80::1"].into());
    g.b.text("AddRule", &(f,));
    assert_eq!((g.rules().len(), &g.rules()[0]["ufw_count"]), (1, &json!(4)));
    assert_eq!((g.ufw4().lines().count(), g.r.read(RULES[1]).lines().count()), (2, 2));
    let out = check_rule(json!({"name": "x", "direction": "out", "local_ports": "5", "remote_addresses": ["10.0.0.1"]}).as_object().unwrap()).unwrap();
    assert_eq!(out.specs(&Networks::default())[0].words("").join(" "), "allow out from any port 5 to 10.0.0.1 comment x");
}

#[test]
fn rules_of_the_ufw_command_are_shown_and_taken_over() {
    let g = rig("fw-foreign", "");
    g.r.write(RULES[0], "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in comment=737368\n### tuple ### deny any any 0.0.0.0/0 any 10.0.0.5 in_lan0\n### tuple ### route:allow any any 0.0.0.0/0 any 0.0.0.0/0 in_lan0\nbroken\n### tuple ### x\n");
    g.r.write(RULES[1], "### tuple ### allow tcp 22 ::/0 any ::/0 in comment=737368\n");
    let l = g.rules();
    assert_eq!(l.len(), 3);
    assert_eq!((&l[0]["name"], &l[0]["families"], &l[0]["origin"]), (&json!("ssh"), &json!([4, 6]), &json!("ufw")));
    assert_eq!((&l[1]["name"], &l[1]["interface"]), (&json!("ufw: block all traffic from 10.0.0.5"), &json!("lan0")));
    let id = |n: usize| l[n]["id"].as_str().unwrap();
    assert_eq!(g.b.error("DeleteRules", &(vec![id(0), "r-none"],)), "Invalid");
    assert!(g.ufw4().contains("tcp 22"), "an unknown id deletes nothing");
    assert_eq!(g.b.error("DeleteRule", &(id(2),)), "Invalid");
    g.b.call("SetRulesEnabled", &(vec![id(0)], false)).unwrap();
    let l = g.rules();
    assert_eq!((&l[0]["name"], &l[0]["status"], &l[0]["origin"]), (&json!("ssh"), &json!("disabled"), &json!("nfua-firewall")));
    assert!(!g.ufw4().contains("tcp 22") && g.r.read(RULES[1]).trim().is_empty());
}

#[test]
fn turning_on_adds_rules_first_and_a_failure_brings_everything_back() {
    let g = rig("fw-on", "");
    g.b.call("SetEnabled", &(true, vec![web()])).unwrap();
    let l = g.run.lines();
    let add = l.iter().position(|x| x.contains("Web server")).unwrap();
    assert!(add < l.iter().position(|x| x == "Ufw --force enable").unwrap());

    let g = rig("fw-onfail", "to any port 99");
    g.r.write(RULES[0], "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in\n");
    let before = snapshot(&g.r.path("/etc"));
    let mut broken = web();
    broken.insert("local_ports", "99".into());
    assert_eq!(g.b.error("SetEnabled", &(true, vec![web(), broken.clone()])), "Failed");
    assert_eq!(before, snapshot(&g.r.path("/etc")));
    assert_eq!(g.rules().len(), 1);
    // An update that fails keeps the old rule.
    let id = g.b.text("AddRule", &(web(),));
    let before = snapshot(&g.r.path("/etc"));
    assert_eq!(g.b.error("UpdateRule", &(id.as_str(), broken)), "Failed");
    assert_eq!(before, snapshot(&g.r.path("/etc")));
    assert_eq!(g.rules().iter().filter(|r| r["status"] == "active").count(), 2);
    assert_eq!(g.b.error("SetEnabled", &(false, vec![web()])), "Invalid");
}

#[test]
fn defaults_profiles_and_logging() {
    let g = rig("fw-def", "default deny outgoing");
    assert_eq!(g.b.error("SetDefaults", &("reject", "deny", "")), "Failed");
    assert_eq!(g.run.lines(), ["Ufw default reject incoming", "Ufw default deny outgoing", "Ufw --force enable"]);
    assert_eq!(g.b.error("SetDefaults", &("open", "", "")), "Invalid");
    assert_eq!(g.b.error("SetDefaults", &("", "", "")), "Invalid");
    assert_eq!(g.b.error("SetLogging", &("loud",)), "Invalid");
    assert_eq!(g.b.auth.asked.lock().unwrap()[0], (SWITCH.to_string(), true));

    let g = rig("fw-prof", "update Other");
    let file = format!("{APPS}/nfua-fw-web");
    g.b.call("UpdateAppProfile", &("Web", "8080/tcp | 8081/udp")).unwrap();
    assert_eq!(g.r.read(&file), "# x\n[Web]\ntitle=Web server\ndescription=d\nports=8080/tcp|8081/udp\n[Other]\nports=1/tcp\n");
    let before = g.r.read(&file);
    assert_eq!(g.b.error("UpdateAppProfile", &("Other", "2/tcp")), "Failed");
    assert_eq!(g.r.read(&file), before);
    for (n, p) in [("Foreign", "1/tcp"), ("None", "1/tcp"), ("Web", "/tcp"), ("Web", "any/tcp"), ("Web", "1"), ("Web", ""), ("Web", "1/tcp\nx"), ("--x", "1/tcp")] {
        assert_eq!(g.b.error("UpdateAppProfile", &(n, p)), "Invalid", "{n} {p:?}");
    }
    assert!(g.r.read(&format!("{APPS}/foreign")).contains("22/tcp"));
}

#[test]
fn allowed_apps_and_file_sharing_stay_local() {
    let g = rig("fw-app", "");
    let sharing = |g: &Rig| match g.b.call("GetFileSharing", &()).unwrap().reply {
        Reply::Bool(b) => b,
        other => panic!("{other:?}"),
    };
    assert_eq!(g.b.error("SetFileSharing", &(true,)), "Invalid", "no private network is connected");
    assert!(!sharing(&g) && g.ufw4().trim().is_empty());
    g.private();
    g.b.call("SetFileSharing", &(true,)).unwrap();
    assert!(sharing(&g));
    let text = g.ufw4();
    assert_eq!(text.lines().count(), 2);
    assert!(text.lines().all(|l| l.contains(" 10.1.2.0/24 ") && l.contains(" in_lan0")), "{text}");
    g.b.call("SetFileSharing", &(false,)).unwrap();
    assert!(!sharing(&g) && g.ufw4().trim().is_empty());

    g.b.call("SetAllowedApp", &("app:Web", true, true)).unwrap();
    let r = g.rules().into_iter().find(|r| r["app"] == "Web").unwrap();
    assert_eq!((&r["name"], &r["profiles"], &r["group"]), (&json!("Web server"), &json!(["private", "public"]), &json!("Allowed apps")));
    g.b.call("SetAllowedApp", &(format!("rule:{}", r["id"].as_str().unwrap()), false, false)).unwrap();
    assert!(g.ufw4().trim().is_empty());
    for key in ["app:None", "Web", "rule:none", "rule:block-all-public", ""] {
        assert_eq!(g.b.error("SetAllowedApp", &(key, true, false)), "Invalid", "{key}");
    }
}

#[test]
fn block_all_is_on_top_and_cannot_be_edited_as_a_rule() {
    let g = rig("fw-block", "");
    g.b.text("AddRule", &(web(),));
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    assert!(g.ufw4().starts_with("### tuple ### deny any any 0.0.0.0/0 any 0.0.0.0/0 in_wan0"), "{}", g.ufw4());
    assert_eq!(g.state()["block_all"], json!({"private": false, "public": true}));
    let id = "block-all-public";
    assert_eq!(g.b.error("DeleteRule", &(id,)), "Invalid");
    assert_eq!(g.b.error("SetRulesEnabled", &(vec![id], false)), "Invalid");
    assert_eq!(g.b.error("UpdateRule", &(id, web())), "Invalid");
    // The same rule under another name would take the switch's rule away with it.
    let twin = Fields::from([("name", "twin".into()), ("action", "deny".into()), ("interface", "wan0".into())]);
    assert_eq!(g.b.error("AddRule", &(twin,)), "Invalid");
    g.private();
    assert!(g.ufw4().contains("deny any any 0.0.0.0/0 any 0.0.0.0/0 in_wan0") && !g.ufw4().contains("in_lan0"));
    g.b.call("SetBlockAll", &("public", false)).unwrap();
    assert!(!g.ufw4().contains("deny"));
    assert_eq!(g.b.error("SetBlockAll", &("domain", true)), "Invalid");
}

#[test]
fn kill_switch_blocks_everything_but_the_tunnel_and_goes_away_cleanly() {
    let g = rig("fw-kill", "");
    g.r.write(UFW_CONF, "ENABLED=no\nLOGLEVEL=low\n");
    g.b.text("AddRule", &(web(),));
    let before = g.ufw4();
    let o = Fields::from([
        ("vpn_name", "Home".into()), ("allow_lan", false.into()), ("interfaces", vec!["wg0", "tun+"].into()),
        ("endpoints", vec!["203.0.113.9:51820/udp", "[2001:db8::1]:443/tcp"].into()),
    ]);
    g.b.call("SetVpnKillSwitch", &(true, o.clone())).unwrap();
    let text = g.ufw4();
    let l: Vec<&str> = text.lines().map(|l| l.split(" comment=").next().unwrap().trim_start_matches("### tuple ### ")).collect();
    assert_eq!(l, [
        "allow any any 0.0.0.0/0 any 0.0.0.0/0 out_wg0", "allow any any 0.0.0.0/0 any 0.0.0.0/0 out_tun+",
        "allow udp 51820 203.0.113.9 any 0.0.0.0/0 out", "allow udp 67 0.0.0.0/0 68 0.0.0.0/0 out",
        "deny any any 0.0.0.0/0 any 0.0.0.0/0 out", "allow tcp 80,443 0.0.0.0/0 any 10.0.0.0/8 in",
    ]);
    let k = g.b.json("GetVpnKillSwitch", &());
    assert_eq!((&k["active"], &k["was_enabled"], &k["endpoints"][1]), (&json!(true), &json!(false), &json!("[2001:db8::1]:443/tcp")));
    assert!(g.state()["enabled"] == true && g.run.lines().contains(&"Ufw --force enable".to_string()));
    // Set again: what was before the first time stays known.
    g.b.call("SetVpnKillSwitch", &(true, Fields::new())).unwrap();
    assert_eq!(g.b.json("GetVpnKillSwitch", &())["was_enabled"], false);
    assert!(g.ufw4().contains("192.168.0.0/16") && g.ufw4().contains("out_wg+"));
    g.b.call("SetVpnKillSwitch", &(false, Fields::new())).unwrap();
    assert_eq!((g.ufw4(), &g.state()["enabled"]), (before, &json!(false)));
    assert_eq!(g.b.json("GetVpnKillSwitch", &())["active"], false);
    for (key, v) in [
        ("endpoints", ZValue::from(vec!["any"])), ("endpoints", vec!["0.0.0.0/0"].into()), ("endpoints", vec!["vpn.example.org"].into()),
        ("endpoints", vec!["1.2.3.4:99999"].into()), ("interfaces", vec!["+"].into()), ("interfaces", vec!["a b"].into()),
        ("vpn_name", "a'b".into()), ("allow_lan", "no".into()), ("other", "x".into()),
    ] {
        assert_eq!(g.b.error("SetVpnKillSwitch", &(true, Fields::from([(key, v.try_clone().unwrap())]))), "Invalid", "{key}={v:?}");
    }
}

#[test]
fn a_kill_switch_that_fails_half_way_leaves_nothing() {
    let g = rig("fw-killfail", "port 67");
    g.b.text("AddRule", &(web(),));
    let before = snapshot(&g.r.path("/"));
    assert_eq!(g.b.error("SetVpnKillSwitch", &(true, Fields::new())), "Failed");
    let same = |v: Vec<(PathBuf, Vec<u8>)>| v.into_iter().filter(|f| !f.0.ends_with("changes.log")).collect::<Vec<_>>();
    assert_eq!(same(before), same(snapshot(&g.r.path("/"))));
}

#[test]
fn policies_are_exported_and_imported_whole_or_not_at_all() {
    let g = rig("fw-import", "port 99");
    g.private();
    g.b.text("AddRule", &(web(),));
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    let policy = g.b.text("ExportPolicy", &());
    let v: Value = serde_json::from_str(&policy).unwrap();
    assert_eq!((v["rules"].as_array().unwrap().len(), &v["block_all"]["public"]), (1, &json!(true)));
    g.b.call("Reset", &()).unwrap();
    assert!(g.rules().is_empty());
    let kept = g.b.text("ImportPolicy", &(policy.as_str(),));
    assert!(g.r.read(&kept).contains(POLICY));
    assert_eq!((g.rules().len(), &g.state()["enabled"], &g.state()["block_all"]["public"]), (2, &json!(true), &json!(true)));
    let before = (snapshot(&g.r.path("/etc")), g.r.read("/var/lib/nfua-firewall/state.json"));
    let mut broken = v.clone();
    broken["rules"][0]["local_ports"] = json!("99");
    broken["rules"].as_array_mut().unwrap().insert(0, json!({"name": "first"}));
    assert_eq!(g.b.error("ImportPolicy", &(broken.to_string(),)), "Failed");
    assert_eq!(before, (snapshot(&g.r.path("/etc")), g.r.read("/var/lib/nfua-firewall/state.json")));
    let runs = g.run.lines().len();
    for (k, x) in [("format", json!("x")), ("rules", json!({})), ("logging", json!("loud")), ("rules", json!([{"name": "a", "x": 1}])), ("rules", json!(["a"]))] {
        let mut bad = v.clone();
        bad[k] = x;
        assert_eq!(g.b.error("ImportPolicy", &(bad.to_string(),)), "Invalid", "{k}");
    }
    assert_eq!((g.b.error("ImportPolicy", &("no json",)), g.run.lines().len()), ("Invalid".into(), runs));
}

#[test]
fn reset_makes_a_backup_first() {
    let g = rig("fw-reset", "");
    g.private();
    g.b.text("AddRule", &(web(),));
    let rules = g.ufw4();
    let name = g.b.text("Reset", &());
    assert!(g.r.read(&name).contains("Web server"));
    let stamp = store::list_backups(&g.r.path("/var/lib/nfua-firewall"), "firewall").pop().unwrap();
    assert_eq!(g.r.read(&format!("/var/lib/nfua-firewall/backups/firewall/{stamp}/user.rules")), rules);
    assert_eq!(g.state()["categories"]["lan0"], "private", "networks keep their type");
    // Without a backup there is no reset.
    let g = rig("fw-noreset", "");
    g.r.write("/var/lib/nfua-firewall/backups", "a file in the way");
    assert_eq!(g.b.error("RestoreDefaults", &()), "Failed");
    assert!(!g.run.lines().iter().any(|l| l.contains("reset")));
}

#[test]
fn records_of_the_old_helper_are_read_and_damaged_ones_never_replaced() {
    let g = rig("fw-old", "");
    let old = r#"{"version": 1, "networks": {"lan0": "private"}, "order": ["rabc"], "rules": {"rabc": {
        "name": "Old", "description": "", "group": "", "direction": "in", "action": "allow", "app": "", "protocol": "tcp",
        "local_ports": "22", "remote_ports": "", "local_addresses": [], "remote_addresses": [], "profiles": ["private"],
        "program": "", "interface": "", "enabled": true, "applied": [{"action": "allow", "direction": "in", "iface": "lan0",
        "proto": "tcp", "comment": "Old", "app": "", "src": "any", "sport": "", "dst": "any", "dport": "22"}]}},
        "kill_switch": {"active": true, "was_enabled": true, "vpn_name": "V", "allow_lan": true, "interfaces": ["wg0"], "endpoints": []}}"#;
    g.r.write("/var/lib/nfua-firewall/state.json", old);
    g.r.write(RULES[0], "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in_lan0 comment=4f6c64\n");
    let l = g.rules();
    assert_eq!((l.len(), &l[0]["id"], &l[0]["status"]), (1, &json!("rabc"), &json!("active")));
    assert_eq!(g.b.json("GetVpnKillSwitch", &())["vpn_name"], "V");
    g.b.call("DeleteRule", &("rabc",)).unwrap();
    assert!(g.ufw4().trim().is_empty());
    g.r.write("/var/lib/nfua-firewall/state.json", "{broken");
    assert_eq!(g.b.error("AddRule", &(web(),)), "Failed");
    assert_eq!(g.r.read("/var/lib/nfua-firewall/state.json"), "{broken");
}

#[test]
fn refused_callers_change_nothing() {
    for (answer, gate, kind) in refusals() {
        let g = rig("fw-deny", "");
        let policy = g.b.text("ExportPolicy", &());
        let before = snapshot(&g.r.path("/etc"));
        let run = fake_ufw(&g.r, "");
        let b = Bench::with(&g.r.config(), Arc::new(Firewall::new(g.r.config(), run.clone())), answer, gate);
        assert_eq!(b.error("SetEnabled", &(true, vec![web()])), kind);
        assert_eq!(b.error("AddRule", &(web(),)), kind);
        assert_eq!(b.error("RestoreDefaults", &()), kind);
        assert_eq!(b.error("SetRulesEnabled", &(vec!["x"], true)), kind);
        assert_eq!(b.error("SetAllowedApp", &("app:Web", true, true)), kind);
        assert_eq!(b.error("SetNetworkCategory", &("lan0", "private")), kind);
        assert_eq!(b.error("UpdateAppProfile", &("Web", "1/tcp")), kind);
        assert_eq!(b.error("SetFileSharing", &(true,)), kind);
        assert_eq!(b.error("SetBlockAll", &("public", true)), kind);
        assert_eq!(b.error("SetVpnKillSwitch", &(true, Fields::new())), kind);
        assert_eq!(b.error("ImportPolicy", &(policy.as_str(),)), kind);
        assert!(run.lines().is_empty(), "{kind}");
        assert_eq!(before, snapshot(&g.r.path("/etc")));
        assert!(g.r.read("/var/lib/nfua-firewall/changes.log").contains("\"event\":\"denied\""));
    }
}

#[test]
fn local_addresses_are_told_from_others() {
    for yes in ["10.0.0.0/8", "192.168.0.0/16", "172.16.0.1", "fe80::/10", "fd00::1"] {
        assert!(is_private(yes), "{yes}");
    }
    for no in ["8.8.8.8", "0.0.0.0/0", "2001:db8::1", "x", ""] {
        assert!(!is_private(no), "{no}");
    }
    assert!(lan_only("Network Discovery") && !lan_only("Web"));
}
