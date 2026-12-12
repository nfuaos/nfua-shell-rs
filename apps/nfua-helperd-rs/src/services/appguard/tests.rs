//! Compiler and decision-model vectors. The same vectors are meant to be replayed against the
//! real hooks in a VM (`eval` mirrors `nfua_fw.bpf.c` line for line).

use super::abi::{self, FwIdent};
use super::compile::{self, compile, Runtime};
use super::eval::{self, Call, Outcome};
use super::*;
use std::net::IpAddr;

const FIREFOX: FwIdent = FwIdent { dev: 1, ino: 100, gen: 7, _pad: 0 };
const CURL: FwIdent = FwIdent { dev: 1, ino: 200, gen: 0, _pad: 0 };
const GAME: FwIdent = FwIdent { dev: 2, ino: 300, gen: 1, _pad: 0 };
const OTHER: FwIdent = FwIdent { dev: 1, ino: 999, gen: 0, _pad: 0 };

fn rule(id: &str, program: &str, action: &str) -> AppRuleIn {
    AppRuleIn {
        id: id.into(),
        name: format!("App: {program}"),
        program: program.into(),
        action: action.into(),
        protocol: "any".into(),
        ..AppRuleIn::default()
    }
}

fn resolver(r: &AppRuleIn) -> Resolved {
    match (r.matcher, r.program.as_str()) {
        (Matcher::Exe | Matcher::ExeChildren, "/usr/bin/firefox") => Resolved::Exe(vec![FIREFOX]),
        (Matcher::Exe | Matcher::ExeChildren, "/usr/bin/curl") => Resolved::Exe(vec![CURL]),
        (Matcher::Exe | Matcher::ExeChildren, "/opt/game/game") => Resolved::Exe(vec![GAME]),
        (Matcher::Service, "apt-daily.service") => Resolved::Cgroups(vec![4242]),
        (Matcher::Uid, "_apt") => Resolved::Uid(42),
        _ => Resolved::Missing,
    }
}

fn build(rules: &[AppRuleIn], s: &Settings) -> Compiled {
    compile(rules, s, Runtime::default(), &resolver).unwrap()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn nothing_to_enforce_loads_nothing() {
    let c = build(&[], &Settings::default());
    assert!(c.is_empty());
    assert!(c.apps.is_empty());
    let off = Settings { enabled: false, ..Settings::default() };
    assert!(build(&[rule("r1", "/usr/bin/firefox", "deny")], &off).is_empty());
}

#[test]
fn block_only_hooks_with_loopback_exempt() {
    let c = build(&[rule("r1", "/usr/bin/firefox", "deny")], &Settings::default());
    let hooks: Vec<_> = c.hooks.iter().copied().collect();
    assert_eq!(
        hooks,
        vec![
            Hook::ExecCheck,
            Hook::Exec,
            Hook::Fork,
            Hook::SockCreate,
            Hook::Connect4,
            Hook::Connect6,
            Hook::Sendmsg4,
            Hook::Sendmsg6
        ]
    );
    let a = c.apps[&FIREFOX];
    assert_eq!(a.flags & abi::FWA_BLOCK_ALL, abi::FWA_BLOCK_ALL);
    assert_ne!(a.flags & abi::FWA_NO_MPTCP, 0);
    assert!(c.enforced.contains("r1"));
}

#[test]
fn block_including_loopback_also_stops_sockets_opened_before() {
    let mut r = rule("r1", "/usr/bin/firefox", "deny");
    r.loopback = true;
    let c = build(&[r], &Settings::default());
    let hooks: Vec<_> = c.hooks.iter().copied().collect();
    // socket() is refused for new sockets, and connect()/sendto() stop the ones a running app
    // opened before the rule (an unconnected UDP socket of a game, say).
    assert_eq!(
        hooks,
        vec![
            Hook::ExecCheck,
            Hook::Exec,
            Hook::Fork,
            Hook::SockCreate,
            Hook::Connect4,
            Hook::Connect6,
            Hook::Sendmsg4,
            Hook::Sendmsg6
        ]
    );
    let call = Call::exe(FIREFOX);
    assert_eq!(eval::sock_create(&c, &call), Outcome::Deny(abi::FWE_APP_BLOCK));
    assert_eq!(eval::connect(&c, &call.udp(), ip("1.1.1.1"), 27015, true), Outcome::Deny(abi::FWE_APP_BLOCK));
    assert_eq!(eval::connect(&c, &call.udp(), ip("127.0.0.1"), 27015, true), Outcome::Deny(abi::FWE_APP_BLOCK));
    // Everything else is untouched.
    assert_eq!(eval::attempt(&c, &Call::exe(OTHER), ip("1.1.1.1"), 443, false), Outcome::Allow);
}

#[test]
fn without_hardening_no_exec_hooks() {
    let s = Settings { hardened: false, ..Settings::default() };
    let mut r = rule("r1", "/usr/bin/firefox", "deny");
    r.loopback = true;
    let c = build(&[r], &s);
    assert_eq!(
        c.hooks.iter().copied().collect::<Vec<_>>(),
        vec![Hook::SockCreate, Hook::Connect4, Hook::Connect6, Hook::Sendmsg4, Hook::Sendmsg6]
    );
    assert_eq!(c.flags & abi::FWC_HARDENED, 0);
}

#[test]
fn blocked_app_keeps_loopback_and_loses_internet() {
    let c = build(&[rule("r1", "/usr/bin/firefox", "deny")], &Settings::default());
    let call = Call::exe(FIREFOX);
    assert_eq!(eval::attempt(&c, &call, ip("127.0.0.1"), 8080, false), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &call.v6(), ip("::1"), 8080, false), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &call, ip("93.184.216.34"), 443, false), Outcome::Deny(abi::FWE_APP_BLOCK));
    // A dual-stack socket to a mapped IPv4 address is still IPv4.
    assert_eq!(
        eval::attempt(&c, &call.v6(), ip("::ffff:93.184.216.34"), 443, false),
        Outcome::Deny(abi::FWE_APP_BLOCK)
    );
    assert_eq!(eval::attempt(&c, &call.udp(), ip("8.8.8.8"), 53, true), Outcome::Deny(abi::FWE_APP_BLOCK));
    // Raw and ping sockets cannot be judged by address later: refused at socket().
    let ping = Call { sock_type: 2, protocol: 1, ..call };
    assert_eq!(eval::sock_create(&c, &ping), Outcome::Deny(abi::FWE_RAW));
    // MPTCP falls back to TCP.
    let mptcp = Call { protocol: 262, ..call };
    assert_eq!(eval::sock_create(&c, &mptcp), Outcome::Deny(abi::FWE_MPTCP));
}

#[test]
fn host_and_port_rules_follow_precedence() {
    let mut allow_host = rule("r1", "/opt/game/game", "allow");
    allow_host.remote_addresses = vec!["203.0.113.0/24".into()];
    let mut deny_host_port = rule("r2", "/opt/game/game", "deny");
    deny_host_port.remote_addresses = vec!["203.0.113.9".into()];
    deny_host_port.remote_ports = "27015".into();
    deny_host_port.protocol = "udp".into();
    let mut deny_port = rule("r3", "/opt/game/game", "deny");
    deny_port.remote_ports = "27000:27100".into();
    deny_port.protocol = "udp".into();
    let c = build(&[allow_host, deny_port, deny_host_port], &Settings::default());
    let a = c.apps[&GAME];
    assert_ne!(a.flags & abi::FWA_NET_RULES, 0);
    assert_ne!(a.flags & abi::FWA_UDP_RULES, 0);
    let rs = &c.rules[&a.app_id];
    // host+port, then host, then port.
    assert_eq!((rs[0].prefix, rs[0].port_lo), (32, 27015));
    assert_eq!((rs[1].prefix, rs[1].port_hi), (24, 0));
    assert_eq!((rs[2].prefix, rs[2].port_lo, rs[2].port_hi), (0, 27000, 27100));

    let udp = Call::exe(GAME).udp();
    assert_eq!(eval::attempt(&c, &udp, ip("203.0.113.9"), 27015, true), Outcome::Deny(abi::FWE_RULE));
    assert_eq!(eval::attempt(&c, &udp, ip("203.0.113.9"), 27016, true), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &udp, ip("198.51.100.1"), 27050, false), Outcome::Deny(abi::FWE_RULE));
    assert_eq!(eval::attempt(&c, &udp, ip("198.51.100.1"), 443, false), Outcome::Allow);
    // TCP is not hit by the UDP rules.
    assert_eq!(eval::attempt(&c, &Call::exe(GAME), ip("198.51.100.1"), 27050, false), Outcome::Allow);
}

#[test]
fn tie_goes_to_deny() {
    let mut a = rule("r1", "/usr/bin/curl", "allow");
    a.remote_ports = "443".into();
    a.protocol = "tcp".into();
    let mut d = rule("r2", "/usr/bin/curl", "deny");
    d.remote_ports = "443".into();
    d.protocol = "tcp".into();
    let c = build(&[a, d], &Settings::default());
    assert_eq!(eval::attempt(&c, &Call::exe(CURL), ip("1.2.3.4"), 443, false), Outcome::Deny(abi::FWE_RULE));
    // Allowed and blocked as a whole: blocked.
    let c2 = build(&[rule("r1", "/usr/bin/curl", "allow"), rule("r2", "/usr/bin/curl", "deny")], &Settings::default());
    assert_eq!(c2.apps[&CURL].flags & (abi::FWA_ALLOW_ALL | abi::FWA_BLOCK_ALL), abi::FWA_BLOCK_ALL);
}

#[test]
fn block_with_allowed_host_exception() {
    let block = rule("r1", "/usr/bin/curl", "deny");
    let mut allow = rule("r2", "/usr/bin/curl", "allow");
    allow.remote_addresses = vec!["10.0.0.0/8".into()];
    let c = build(&[block, allow], &Settings::default());
    let call = Call::exe(CURL);
    // Not refused at socket(): the exception needs the address.
    assert_eq!(eval::sock_create(&c, &call), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &call, ip("10.1.2.3"), 443, false), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &call, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_APP_BLOCK));
}

#[test]
fn deny_by_default_blocks_the_unknown_and_spares_the_allowed() {
    let s = Settings { mode: "deny".into(), ..Settings::default() };
    let c = build(&[rule("r1", "/usr/bin/firefox", "allow")], &s);
    assert_eq!(c.mode, abi::FWM_DENY);
    assert!(c.hooks.contains(&Hook::Sendmsg6));
    assert_eq!(eval::attempt(&c, &Call::exe(FIREFOX), ip("1.1.1.1"), 443, false), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &Call::exe(OTHER), ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_DEFAULT));
    // Loopback stays open, so the local resolver keeps working.
    assert_eq!(eval::attempt(&c, &Call::exe(OTHER).udp(), ip("127.0.0.53"), 53, true), Outcome::Allow);
    // A copied binary has a new inode: unknown, so denied (§12.1).
    let copy = FwIdent::new(FIREFOX.dev, FIREFOX.ino + 1, 0);
    assert_eq!(eval::attempt(&c, &Call::exe(copy), ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_DEFAULT));
    // Kernel threads (no identity) are always allowed.
    let kthread = Call { ident: None, ..Call::exe(OTHER) };
    assert_eq!(eval::attempt(&c, &kthread, ip("1.1.1.1"), 443, false), Outcome::Allow);
    // Even with deny-by-default and no rules at all, the hooks load.
    assert!(!build(&[], &s).is_empty());
}

#[test]
fn loopback_enforcement_is_opt_in() {
    let mut r = rule("r1", "/usr/bin/curl", "deny");
    r.remote_ports = "5432".into();
    r.protocol = "tcp".into();
    let c = build(&[r.clone()], &Settings::default());
    assert_eq!(eval::attempt(&c, &Call::exe(CURL), ip("127.0.0.1"), 5432, false), Outcome::Allow);
    r.loopback = true;
    let c = build(&[r], &Settings::default());
    assert_eq!(eval::attempt(&c, &Call::exe(CURL), ip("127.0.0.1"), 5432, false), Outcome::Deny(abi::FWE_RULE));
}

#[test]
fn service_and_uid_matchers() {
    let mut svc = rule("r1", "apt-daily.service", "deny");
    svc.matcher = Matcher::Service;
    let mut user = rule("r2", "_apt", "deny");
    user.matcher = Matcher::Uid;
    let c = build(&[svc, user], &Settings::default());
    assert_ne!(c.flags & abi::FWC_HAS_CG, 0);
    assert_ne!(c.flags & abi::FWC_HAS_UID, 0);
    let mut call = Call::exe(OTHER);
    call.cgroups = [1, 4242, 0, 0, 0, 0, 0, 0];
    assert_eq!(eval::attempt(&c, &call, ip("1.1.1.1"), 80, false), Outcome::Deny(abi::FWE_APP_BLOCK));
    let mut by_uid = Call::exe(OTHER);
    by_uid.uid = 42;
    assert_eq!(eval::attempt(&c, &by_uid, ip("1.1.1.1"), 80, false), Outcome::Deny(abi::FWE_APP_BLOCK));
    assert_eq!(eval::attempt(&c, &Call::exe(OTHER), ip("1.1.1.1"), 80, false), Outcome::Allow);
}

#[test]
fn exe_children_sets_inherit() {
    let mut r = rule("r1", "/usr/bin/curl", "deny");
    r.matcher = Matcher::ExeChildren;
    let s = Settings { hardened: false, ..Settings::default() };
    let c = build(&[r], &s);
    assert_ne!(c.apps[&CURL].flags & abi::FWA_INHERIT, 0);
    // Inheritance lives in the exec stamp and is copied on fork, so all exec hooks come even
    // without hardening.
    for h in [Hook::ExecCheck, Hook::Exec, Hook::Fork] {
        assert!(c.hooks.contains(&h), "{h:?}");
    }
    // A child of the blocked launcher has no rule of its own: the launcher's block still holds.
    let child = Call { inherited: Some(CURL), ..Call::exe(OTHER) };
    assert_eq!(eval::attempt(&c, &child, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_APP_BLOCK));
    assert_eq!(eval::attempt(&c, &Call::exe(OTHER), ip("1.1.1.1"), 443, false), Outcome::Allow);
}

#[test]
fn an_inherited_allow_never_masks_a_block_of_the_child() {
    // Deny by default; the launcher and everything it starts may go online; one child is blocked.
    let mut launcher = rule("r1", "/usr/bin/curl", "allow");
    launcher.matcher = Matcher::ExeChildren;
    let d = Settings { mode: "deny".into(), ..Settings::default() };
    let c = build(&[launcher, rule("r2", "/usr/bin/firefox", "deny")], &d);
    let blocked_child = Call { inherited: Some(CURL), ..Call::exe(FIREFOX) };
    assert_eq!(eval::attempt(&c, &blocked_child, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_APP_BLOCK));
    // Another child is let through by the launcher's rule, which nothing else would allow.
    let other_child = Call { inherited: Some(CURL), ..Call::exe(OTHER) };
    assert_eq!(eval::attempt(&c, &other_child, ip("1.1.1.1"), 443, false), Outcome::Allow);
    assert_eq!(eval::attempt(&c, &Call::exe(OTHER), ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_DEFAULT));
    // A launcher whose own rule does not follow children gives nothing to them.
    let plain = build(&[rule("r1", "/usr/bin/curl", "allow")], &d);
    assert_eq!(eval::attempt(&plain, &other_child, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_DEFAULT));
}

#[test]
fn blocking_an_interpreter_blocks_its_scripts() {
    // python3 is blocked. A `#!` script is stamped as itself (hardened identity), and the
    // interpreter behind it is the other file of the exec: it can deny, never allow.
    let c = build(&[rule("r1", "/usr/bin/curl", "deny")], &Settings::default());
    let script = Call { alt: Some(CURL), ..Call::exe(OTHER) };
    assert_eq!(eval::attempt(&c, &script, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_APP_BLOCK));
    assert_eq!(eval::sock_create(&c, &Call { protocol: 1, sock_type: 2, ..script }), Outcome::Deny(abi::FWE_RAW));
    // An allow of the other file never lets anything through (an exe swap earns nothing).
    let d = Settings { mode: "deny".into(), ..Settings::default() };
    let allow = build(&[rule("r1", "/usr/bin/curl", "allow")], &d);
    assert_eq!(eval::attempt(&allow, &script, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_DEFAULT));
    // A host exception of the other file is no allow either, but its deny holds.
    let mut except = rule("r1", "/usr/bin/curl", "deny");
    except.remote_ports = "443".into();
    let h = build(&[except], &Settings::default());
    assert_eq!(eval::attempt(&h, &script, ip("1.1.1.1"), 443, false), Outcome::Deny(abi::FWE_RULE));
    assert_eq!(eval::attempt(&h, &script, ip("1.1.1.1"), 80, false), Outcome::Allow);
}

#[test]
fn apps_with_host_rules_get_no_raw_or_ping_sockets() {
    // An ICMP tunnel would pass every host rule: ping and raw sockets are refused.
    let mut r = rule("r1", "/usr/bin/curl", "deny");
    r.remote_addresses = vec!["203.0.113.9".into()];
    let c = build(&[r], &Settings::default());
    let ping = Call { sock_type: 2, protocol: 1, ..Call::exe(CURL) };
    let raw = Call { sock_type: 3, protocol: 255, ..Call::exe(CURL) };
    assert_eq!(eval::sock_create(&c, &ping), Outcome::Deny(abi::FWE_RAW));
    assert_eq!(eval::sock_create(&c, &raw), Outcome::Deny(abi::FWE_RAW));
    assert_eq!(eval::sock_create(&c, &Call::exe(CURL)), Outcome::Allow);
    // Block with an allowed host exception: the same.
    let mut allow_host = rule("r2", "/usr/bin/curl", "allow");
    allow_host.remote_addresses = vec!["203.0.113.9".into()];
    let c2 = build(&[rule("r1", "/usr/bin/curl", "deny"), allow_host], &Settings::default());
    assert_eq!(eval::sock_create(&c2, &ping), Outcome::Deny(abi::FWE_RAW));
    assert_eq!(eval::sock_create(&c2, &Call::exe(OTHER)), Outcome::Allow);
}

#[test]
fn missing_programs_wait() {
    let c = build(&[rule("r1", "/nonexistent/app", "deny")], &Settings::default());
    assert!(c.waiting.contains("r1"));
    assert!(c.enforced.is_empty());
    assert!(c.is_empty());
}

#[test]
fn caps_are_enforced_before_any_switch() {
    let many: Vec<AppRuleIn> = (0..65)
        .map(|i| {
            let mut r = rule(&format!("r{i}"), "/usr/bin/curl", "deny");
            r.remote_ports = format!("{}", 1000 + i);
            r.protocol = "tcp".into();
            r
        })
        .collect();
    let err = compile(&many, &Settings::default(), Runtime::default(), &resolver).unwrap_err();
    assert!(err.contains("at most 64"), "{err}");
    let lots = |_: &AppRuleIn| Resolved::Exe((0..8193).map(|i| FwIdent::new(9, i, 0)).collect());
    let err = compile(&[rule("r1", "/x", "deny")], &Settings::default(), Runtime::default(), &lots).unwrap_err();
    assert!(err.contains("8192"), "{err}");
}

#[test]
fn monitor_bits_are_runtime_only() {
    // A live view sets FWC_MONITOR/FWC_ATTRIB in fw_live; a ruleset never carries them, so
    // closing the view needs no new generation and another process's commit cannot drop them.
    let rt = Runtime { monitor: true, alerts: false };
    let c = compile(&[rule("r1", "/usr/bin/firefox", "deny")], &Settings::default(), rt, &resolver).unwrap();
    assert_eq!(c.flags & (abi::FWC_MONITOR | abi::FWC_ATTRIB), 0);
    let none = compile(&[], &Settings::default(), rt, &resolver).unwrap();
    assert!(none.hooks.contains(&Hook::SockCreate));
    let attrib = Settings { attrib: true, ..Settings::default() };
    assert_ne!(compile(&[], &attrib, Runtime::default(), &resolver).unwrap().flags & abi::FWC_ATTRIB, 0);
}

#[test]
fn addresses_and_ports_parse() {
    assert_eq!(compile::port_ranges("").unwrap(), vec![(0, 0)]);
    assert_eq!(compile::port_ranges("80,443,1000:2000").unwrap(), vec![(80, 80), (443, 443), (1000, 2000)]);
    assert!(compile::port_ranges("0").is_err());
    assert!(compile::port_ranges("9:1").is_err());
    let (f, p, a) = compile::parse_net("10.1.0.0/16").unwrap().unwrap();
    assert_eq!((f, p, &a[..4]), (4, 16, &[10, 1, 0, 0][..]));
    let (f, p, _) = compile::parse_net("2001:db8::/32").unwrap().unwrap();
    assert_eq!((f, p), (6, 32));
    let (f, p, a) = compile::parse_net("::ffff:192.0.2.0/120").unwrap().unwrap();
    assert_eq!((f, p, &a[..4]), (4, 24, &[192, 0, 2, 0][..]));
    assert!(compile::parse_net("::ffff:192.0.2.0/64").is_err());
    assert!(compile::parse_net("10.0.0.0/33").is_err());
    assert!(compile::parse_net("any").unwrap().is_none());
    assert!(compile::parse_net("x").is_err());
}

#[test]
fn app_ids_are_stable_and_distinct() {
    let mut taken = std::collections::BTreeSet::new();
    let a = compile::app_id("exe|/usr/bin/firefox", &taken);
    assert_eq!(a, compile::app_id("exe|/usr/bin/firefox", &taken));
    taken.insert(a);
    let b = compile::app_id("exe|/usr/bin/firefox", &taken);
    assert_ne!(a, b);
    assert_ne!(b, 0);
}

#[test]
fn lockdown_text() {
    assert_eq!(lockdown_mode("[none] integrity confidentiality\n"), "none");
    assert_eq!(lockdown_mode("none [integrity] confidentiality"), "integrity");
    assert_eq!(lockdown_mode(""), "none");
}

#[test]
fn settings_normalize() {
    let s = Settings { mode: "weird".into(), fail: "x".into(), ..Settings::default() }.normalized();
    assert_eq!((s.mode.as_str(), s.fail.as_str()), ("allow", "lockdown"));
    let d: Settings = serde_json::from_str(r#"{"mode":"deny"}"#).unwrap();
    assert!(d.deny_by_default() && d.enabled && d.hardened);
    assert_eq!(Matcher::parse("exe+children"), Some(Matcher::ExeChildren));
    assert_eq!(serde_json::to_string(&Matcher::ExeChildren).unwrap(), "\"exe+children\"");
    assert_eq!(Matcher::parse("bogus"), None);
}
