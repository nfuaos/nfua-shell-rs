//! App Guard against a real kernel, inside a throwaway VM (`scripts/appguard-qemu-verify.sh`).
//! Never run this on a real system: it loads, pins and attaches the programs at the root cgroup.
//!
//! `appguard_vmtest run` drives the real `KernelGuard` through every step and spawns copies of
//! itself (`probe ...`) as the apps under test; each step prints `PASS name` or `FAIL name: why`.

use nfua_helperd_rs::services::appguard::kernel::KernelGuard;
use nfua_helperd_rs::services::appguard::{abi, compile, AppRuleIn, Compiled, Guard, Hook, Matcher, Resolved, Settings};
use nfua_helperd_rs::Config;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

const ME: &str = "/bin/vmtest";
const BLOCKED: &str = "/bin/blocked";
const WEB: &str = "/bin/web";
const LAUNCHER: &str = "/bin/launcher";
/// `#!/bin/blocked`: a script run by the blocked program.
const SCRIPT: &str = "/bin/x.sh";
/// `#!/bin/web`: a script run by an allowed program.
const WEB_SCRIPT: &str = "/bin/y.sh";
const STATE: &str = "/run/ag-state";

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn sockaddr4(ip: [u8; 4], port: u16) -> libc::sockaddr_in {
    libc::sockaddr_in {
        sin_family: libc::AF_INET as u16,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(ip) },
        sin_zero: [0; 8],
    }
}

/// One network attempt; prints the errno name (`OK` when it worked).
fn probe(args: &[String]) -> i32 {
    let kind = args.first().map(String::as_str).unwrap_or("");
    let ip4 = |s: &str| -> [u8; 4] {
        let v: Vec<u8> = s.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        [v[0], v[1], v[2], v[3]]
    };
    let port: u16 = args.get(2).and_then(|p| p.parse().ok()).unwrap_or(80);
    // SAFETY: plain socket calls on owned fds with valid sockaddr structs.
    let rc = unsafe {
        match kind {
            "tcp" | "udp-connect" | "udp" | "tfo" => {
                let ty = if kind == "tcp" || kind == "tfo" { libc::SOCK_STREAM } else { libc::SOCK_DGRAM };
                let fd = libc::socket(libc::AF_INET, ty, 0);
                if fd < 0 {
                    errno()
                } else {
                    let a = sockaddr4(ip4(&args[1]), port);
                    let p = &a as *const libc::sockaddr_in as *const libc::sockaddr;
                    let l = std::mem::size_of::<libc::sockaddr_in>() as u32;
                    let r = match kind {
                        "udp" => libc::sendto(fd, b"x".as_ptr().cast(), 1, 0, p, l) as i32,
                        "tfo" => libc::sendto(fd, b"x".as_ptr().cast(), 1, libc::MSG_FASTOPEN, p, l) as i32,
                        _ => libc::connect(fd, p, l),
                    };
                    if r < 0 {
                        errno()
                    } else {
                        0
                    }
                }
            }
            "v6mapped" => {
                let fd = libc::socket(libc::AF_INET6, libc::SOCK_STREAM, 0);
                let mut a: libc::sockaddr_in6 = std::mem::zeroed();
                a.sin6_family = libc::AF_INET6 as u16;
                a.sin6_port = port.to_be();
                let v4 = ip4(&args[1]);
                a.sin6_addr.s6_addr = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, v4[0], v4[1], v4[2], v4[3]];
                let r = libc::connect(fd, &a as *const _ as *const libc::sockaddr, std::mem::size_of_val(&a) as u32);
                if r < 0 {
                    errno()
                } else {
                    0
                }
            }
            "ping" => {
                let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP);
                if fd < 0 {
                    errno()
                } else {
                    0
                }
            }
            "mptcp" => {
                let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 262);
                if fd < 0 {
                    errno()
                } else {
                    0
                }
            }
            "spoof" => {
                // Swap the exe link to an allowed program (PR_SET_MM_EXE_FILE), then connect.
                let f = std::fs::File::open(ME).unwrap();
                let r = libc::prctl(libc::PR_SET_MM, libc::PR_SET_MM_EXE_FILE, f.as_raw_fd() as libc::c_ulong, 0, 0);
                if r != 0 {
                    println!("spoof-prctl-failed {}", errno());
                }
                let link = std::fs::read_link("/proc/self/exe").map(|p| p.display().to_string()).unwrap_or_default();
                println!("exe-now {link}");
                return probe(&["tcp".into(), args[1].clone(), args[2].clone()]);
            }
            "spawn" => {
                // Start another program (fork + exec) and report what its probe got.
                let out = Command::new(&args[1]).arg("probe").args(&args[2..]).output();
                let got = out.map(|o| String::from_utf8_lossy(&o.stdout).lines().last().unwrap_or("").to_string());
                println!("{}", got.unwrap_or_else(|e| e.to_string()));
                return 0;
            }
            "execfd" => {
                // Create an unconnected UDP socket, then become another program with it.
                let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
                let prog = std::ffi::CString::new(args[1].as_str()).unwrap();
                let argv: Vec<std::ffi::CString> = [args[1].as_str(), "probe", "usefd", &fd.to_string(), &args[2], &args[3]]
                    .iter()
                    .map(|a| std::ffi::CString::new(*a).unwrap())
                    .collect();
                let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
                ptrs.push(std::ptr::null());
                libc::execv(prog.as_ptr(), ptrs.as_ptr());
                errno()
            }
            "usefd" => {
                let fd: i32 = args[1].parse().unwrap_or(-1);
                let port: u16 = args.get(3).and_then(|p| p.parse().ok()).unwrap_or(53);
                let a = sockaddr4(ip4(&args[2]), port);
                let r = libc::sendto(
                    fd,
                    b"x".as_ptr().cast(),
                    1,
                    0,
                    &a as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as u32,
                );
                if r < 0 {
                    errno()
                } else {
                    0
                }
            }
            "hold" => {
                // An unconnected UDP socket opened now and used after the next stdin line.
                let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
                println!("{}", if fd < 0 { "SOCKET-FAILED" } else { "READY" });
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                let a = sockaddr4(ip4(&args[1]), port);
                let r = libc::sendto(
                    fd,
                    b"x".as_ptr().cast(),
                    1,
                    0,
                    &a as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as u32,
                );
                if r < 0 {
                    errno()
                } else {
                    0
                }
            }
            "fork" => {
                let pid = libc::fork();
                if pid == 0 {
                    let code = probe(&["tcp".into(), args[1].clone(), args[2].clone()]);
                    libc::_exit(code);
                }
                let mut st = 0;
                libc::waitpid(pid, &mut st, 0);
                return 0;
            }
            _ => libc::EINVAL,
        }
    };
    let name = match rc {
        0 => "OK".to_string(),
        libc::EPERM => "EPERM".into(),
        libc::ENETUNREACH => "ENETUNREACH".into(),
        libc::ECONNREFUSED => "ECONNREFUSED".into(),
        libc::EPROTONOSUPPORT => "EPROTONOSUPPORT".into(),
        libc::EACCES => "EACCES".into(),
        n => format!("E{n}"),
    };
    println!("{name}");
    0
}

struct T {
    failed: u32,
}

impl T {
    fn check(&mut self, name: &str, ok: bool, why: &str) {
        if ok {
            println!("PASS {name}");
        } else {
            self.failed += 1;
            println!("FAIL {name}: {why}");
        }
        let _ = std::io::stdout().flush();
    }

    /// Run `prog probe ...` and compare its last line.
    fn expect(&mut self, name: &str, prog: &str, args: &[&str], want: &dyn Fn(&str) -> bool) {
        let out = Command::new(prog).arg("probe").args(args).output();
        let got = out
            .as_ref()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().last().unwrap_or("").to_string())
            .unwrap_or_else(|e| e.to_string());
        self.check(name, want(&got), &format!("{prog} {args:?} -> {got:?}"));
    }
}

fn rules_for(list: &[(&str, &str)]) -> Vec<AppRuleIn> {
    list.iter()
        .enumerate()
        .map(|(i, (p, a))| AppRuleIn {
            id: format!("r{i}"),
            name: p.to_string(),
            program: p.to_string(),
            action: a.to_string(),
            protocol: "any".into(),
            ..AppRuleIn::default()
        })
        .collect()
}

fn with_children(mut r: AppRuleIn) -> AppRuleIn {
    r.matcher = Matcher::ExeChildren;
    r
}

fn build(guard: &KernelGuard, rules: &[AppRuleIn], s: &Settings) -> Compiled {
    let mut keys = BTreeMap::new();
    for r in rules {
        if let Ok(k) = guard.ident_of(Path::new(&r.program)) {
            keys.insert(r.program.clone(), k);
        }
    }
    compile::compile(rules, s, compile::Runtime::default(), &|r| match (r.matcher, keys.get(&r.program)) {
        (Matcher::Exe | Matcher::ExeChildren, Some(k)) => Resolved::Exe(vec![*k]),
        _ => Resolved::Missing,
    })
    .expect("compile")
}

fn apply(t: &mut T, guard: &KernelGuard, c: &Compiled, generation: u64, what: &str) {
    let r = guard.stage(c, generation).and_then(|()| guard.commit(c, generation));
    t.check(&format!("apply {what}"), r.is_ok(), &format!("{r:?}"));
}

fn run() -> i32 {
    let mut t = T { failed: 0 };
    let cfg = Config::default();
    let guard = KernelGuard::new(&cfg, STATE.into());
    let lsm = std::fs::read_to_string("/sys/kernel/security/lsm").unwrap_or_default();
    println!("INFO kernel {} lsm {}", std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim(), lsm.trim());

    // Identity: the kernel iterator and stat agree on a plain filesystem.
    let it = guard.ident_of(Path::new(BLOCKED));
    let st = nfua_helperd_rs::services::appguard::ident::ident_stat(Path::new(BLOCKED));
    t.check("ident via iter/task_file", it.is_ok(), &format!("{it:?}"));
    if let (Ok(a), Ok(b)) = (&it, &st) {
        t.check("ident iter == stat (dev, ino)", a.dev == b.dev && a.ino == b.ino, &format!("{a:?} vs {b:?}"));
    }

    // 1. Block one app (loopback exempt): the verifier must accept every program.
    let s = Settings::default();
    let c = build(&guard, &rules_for(&[(BLOCKED, "deny")]), &s);
    apply(&mut t, &guard, &c, 1, "block");
    let status = guard.status();
    println!("INFO status {status:?}");
    t.check("loaded + generation 1", status.loaded && status.generation == 1, &format!("{status:?}"));
    for h in [Hook::ExecCheck, Hook::Exec, Hook::Fork, Hook::SockCreate, Hook::Connect4, Hook::Connect6, Hook::Sendmsg4, Hook::Sendmsg6] {
        t.check(&format!("pinned link {}", h.name()), Path::new(&format!("/sys/fs/bpf/nfua-fw/links/{}", h.name())).exists(), "missing");
    }
    let eperm = |s: &str| s == "EPERM";
    let not_eperm = |s: &str| !s.is_empty() && s != "EPERM";
    t.expect("blocked tcp connect", BLOCKED, &["tcp", "10.0.2.2", "80"], &eperm);
    t.expect("blocked udp sendto", BLOCKED, &["udp", "10.0.2.2", "53"], &eperm);
    t.expect("blocked connected udp", BLOCKED, &["udp-connect", "10.0.2.2", "53"], &eperm);
    t.expect("blocked tcp fast open", BLOCKED, &["tfo", "10.0.2.2", "80"], &eperm);
    t.expect("blocked v4-mapped v6", BLOCKED, &["v6mapped", "10.0.2.2", "80"], &eperm);
    t.expect("blocked ping socket", BLOCKED, &["ping"], &eperm);
    t.expect("blocked mptcp socket", BLOCKED, &["mptcp"], &|s| s == "EPERM" || s == "EPROTONOSUPPORT");
    t.expect("blocked forked child", BLOCKED, &["fork", "10.0.2.2", "80"], &eperm);
    t.expect("blocked exe spoof (PR_SET_MM_EXE_FILE)", BLOCKED, &["spoof", "10.0.2.2", "80"], &eperm);
    t.expect("blocked loopback stays open", BLOCKED, &["tcp", "127.0.0.1", "9"], &not_eperm);
    t.expect("other app untouched", WEB, &["tcp", "10.0.2.2", "80"], &not_eperm);
    t.expect("other app udp untouched", WEB, &["udp", "10.0.2.2", "53"], &not_eperm);

    let events = guard.drain_events();
    t.check("denial events in the ring buffer", !events.is_empty(), "none");
    let hits = guard.hits();
    t.check("fw_hits counts denials", hits.values().any(|h| h.0 >= 3), &format!("{hits:?}"));
    println!("INFO stats {:?}", guard.status().stats);

    // Zero cost for connected traffic: 1000 sends on a connected UDP socket never run a hook.
    let _ = std::fs::write("/proc/sys/kernel/bpf_stats_enabled", "1");
    let runs = |p: &str| {
        nfua_bpf::sys::obj_get(Path::new(&format!("/sys/fs/bpf/nfua-fw/prog/{p}")))
            .and_then(|fd| nfua_bpf::sys::prog_info(std::os::fd::AsFd::as_fd(&fd)))
            .map(|i| i.run_cnt)
            .unwrap_or(u64::MAX)
    };
    let (send0, conn0) = (runs("fw_sendmsg4"), runs("fw_connect4"));
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.connect("127.0.0.1:9").unwrap();
    for _ in 0..1000 {
        let _ = udp.send(b"x");
    }
    let (send1, conn1) = (runs("fw_sendmsg4"), runs("fw_connect4"));
    t.check(
        "connected UDP: 1000 sends, 0 sendmsg hook runs",
        send1 == send0 && send0 != u64::MAX,
        &format!("sendmsg runs {send0} -> {send1}"),
    );
    t.check("one connect() = one hook run", conn1 == conn0 + 1, &format!("connect runs {conn0} -> {conn1}"));
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    for _ in 0..100 {
        let _ = free.send_to(b"x", "127.0.0.1:9");
    }
    t.check("unconnected sendto runs the hook", runs("fw_sendmsg4") == send1 + 100, "count differs");
    let _ = std::fs::write("/proc/sys/kernel/bpf_stats_enabled", "0");

    // 2. Live view: the owner of a socket comes from fw_sk through sock_diag.
    let _ = guard.set_monitor(true);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut diag = nfua_common_rs::net::sockdiag::SockDiag::new();
    let (map_id, map_fd) = guard.sk_map().expect("fw_sk map");
    let rows = diag.dump(2, 6, &[map_fd.as_raw_fd()]).unwrap_or_default();
    let mine = rows.iter().find(|r| r.dport == port && r.storage(map_id).is_some());
    let owner = mine.and_then(|r| abi::read::<abi::FwSk>(r.storage(map_id).unwrap()));
    t.check(
        "INET_DIAG_REQ_SK_BPF_STORAGES gives the owner",
        owner.is_some_and(|o| o.tgid == std::process::id()),
        &format!("rows {} owner {owner:?}", rows.len()),
    );
    let _ = guard.set_monitor(false);

    // 3. The helper exits: the pins keep enforcing in a new process.
    t.expect("still enforced from another process", ME, &["recheck"], &|s| s == "EPERM");

    // 4. Host rule: block one port only, keep the rest.
    let mut r = rules_for(&[(BLOCKED, "deny")]);
    r[0].remote_ports = "443".into();
    r[0].protocol = "tcp".into();
    let c2 = build(&guard, &r, &s);
    apply(&mut t, &guard, &c2, 2, "host rule");
    t.expect("rule port denied", BLOCKED, &["tcp", "10.0.2.2", "443"], &eperm);
    t.expect("other port allowed", BLOCKED, &["tcp", "10.0.2.2", "80"], &not_eperm);
    t.check("sendmsg hooks detached (tcp-only rule)", !Path::new("/sys/fs/bpf/nfua-fw/links/sendmsg4").exists(), "still pinned");
    t.expect("host-rule app gets no ping socket", BLOCKED, &["ping"], &eperm);
    t.expect("other app keeps its ping socket", WEB, &["ping"], &|s| s == "OK");

    // 5. Deny by default with one allowed app.
    let d = Settings { mode: "deny".into(), ..Settings::default() };
    let c3 = build(&guard, &rules_for(&[(WEB, "allow")]), &d);
    apply(&mut t, &guard, &c3, 3, "deny by default");
    t.expect("unknown app denied", BLOCKED, &["tcp", "10.0.2.2", "80"], &eperm);
    t.expect("allowed app passes", WEB, &["tcp", "10.0.2.2", "80"], &not_eperm);
    t.expect("loopback open in deny mode", BLOCKED, &["tcp", "127.0.0.1", "9"], &not_eperm);

    // 6. Block including loopback, with an unconnected UDP socket the app opened before the rule.
    let mut holder = Command::new(BLOCKED)
        .args(["probe", "hold", "10.0.2.2", "53"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("holder");
    let mut out = std::io::BufReader::new(holder.stdout.take().unwrap());
    let mut ready = String::new();
    let _ = std::io::BufRead::read_line(&mut out, &mut ready);
    t.check("holder opened its socket before the rule", ready.trim() == "READY", ready.trim());
    let mut lb = rules_for(&[(BLOCKED, "deny")]);
    lb[0].loopback = true;
    let c4 = build(&guard, &lb, &s);
    apply(&mut t, &guard, &c4, 4, "block with loopback");
    t.check("connect hooks attached", Path::new("/sys/fs/bpf/nfua-fw/links/connect4").exists(), "not pinned");
    t.check("sendmsg hooks attached", Path::new("/sys/fs/bpf/nfua-fw/links/sendmsg4").exists(), "not pinned");
    let _ = holder.stdin.as_mut().map(|i| i.write_all(b"go\n"));
    let mut sent = String::new();
    let _ = std::io::BufRead::read_line(&mut out, &mut sent);
    let _ = holder.wait();
    t.check("socket opened before the rule cannot sendto", sent.trim() == "EPERM", sent.trim());
    t.expect("loopback blocked too", BLOCKED, &["tcp", "127.0.0.1", "9"], &eperm);
    t.expect("new sockets refused", BLOCKED, &["udp", "10.0.2.2", "53"], &eperm);

    // 6b. A socket made by an allowed program, kept across exec of a blocked one.
    // WEB has a rule of its own, so its socket carries a cached allow.
    let c4b = build(&guard, &rules_for(&[(BLOCKED, "deny"), (WEB, "allow")]), &s);
    apply(&mut t, &guard, &c4b, 41, "block (exec keeps a socket)");
    t.expect("allowed program's socket after exec of a blocked one", WEB, &["execfd", BLOCKED, "10.0.2.2", "53"], &eperm);
    t.expect("the same socket under an allowed program", WEB, &["execfd", WEB, "10.0.2.2", "53"], &not_eperm);
    let exes = guard.exe_idents().unwrap_or_default();
    let me = guard.ident_of(Path::new(ME));
    t.check(
        "exe iterator reports this process",
        me.as_ref().is_ok_and(|k| exes.get(&std::process::id()) == Some(k)),
        &format!("{} entries, me {me:?}", exes.len()),
    );

    // 7. `#!` scripts: blocking the interpreter blocks every script it runs.
    let c5 = build(&guard, &rules_for(&[(BLOCKED, "deny")]), &s);
    apply(&mut t, &guard, &c5, 5, "block the interpreter");
    t.expect("script of a blocked interpreter (hardened)", SCRIPT, &["tcp", "10.0.2.2", "80"], &eperm);
    t.expect("script of an allowed interpreter", WEB_SCRIPT, &["tcp", "10.0.2.2", "80"], &not_eperm);
    let c6 = build(&guard, &rules_for(&[(WEB_SCRIPT, "deny")]), &s);
    apply(&mut t, &guard, &c6, 6, "block one script");
    t.expect("a blocked script (hardened stamp)", WEB_SCRIPT, &["tcp", "10.0.2.2", "80"], &eperm);
    t.expect("its interpreter alone", WEB, &["tcp", "10.0.2.2", "80"], &not_eperm);
    let soft = Settings { hardened: false, ..Settings::default() };
    let c7 = build(&guard, &rules_for(&[(BLOCKED, "deny")]), &soft);
    apply(&mut t, &guard, &c7, 7, "block the interpreter, hardened off");
    t.expect("script of a blocked interpreter (hardened off)", SCRIPT, &["tcp", "10.0.2.2", "80"], &eperm);

    // 8. "and the programs it starts" with hardened identity off.
    let kids = vec![with_children(rules_for(&[(LAUNCHER, "deny")]).remove(0))];
    let c8 = build(&guard, &kids, &soft);
    apply(&mut t, &guard, &c8, 8, "launcher + children, hardened off");
    for h in [Hook::ExecCheck, Hook::Exec, Hook::Fork] {
        t.check(&format!("{} hooked without hardening", h.name()), Path::new(&format!("/sys/fs/bpf/nfua-fw/links/{}", h.name())).exists(), "missing");
    }
    t.expect("launcher blocked", LAUNCHER, &["tcp", "10.0.2.2", "80"], &eperm);
    t.expect("child of the launcher blocked", LAUNCHER, &["spawn", WEB, "tcp", "10.0.2.2", "80"], &eperm);
    t.expect("grandchild blocked", LAUNCHER, &["spawn", ME, "spawn", WEB, "tcp", "10.0.2.2", "80"], &eperm);
    t.expect("same program started elsewhere is free", WEB, &["tcp", "10.0.2.2", "80"], &not_eperm);

    // 9. An inherited allow never masks a block of the child (deny by default).
    let mut mix = vec![with_children(rules_for(&[(LAUNCHER, "allow")]).remove(0))];
    mix.extend(rules_for(&[(BLOCKED, "deny")]));
    let c9 = build(&guard, &mix, &d);
    apply(&mut t, &guard, &c9, 9, "launcher allowed + children, one child blocked");
    t.expect("child allowed through the launcher", LAUNCHER, &["spawn", WEB, "tcp", "10.0.2.2", "80"], &not_eperm);
    t.expect("blocked child stays blocked", LAUNCHER, &["spawn", BLOCKED, "tcp", "10.0.2.2", "80"], &eperm);
    t.expect("the same child alone is denied by default", WEB, &["tcp", "10.0.2.2", "80"], &eperm);

    // 10. Generation numbers past 16 bits keep working (the cache holds the full word).
    let c10 = build(&guard, &rules_for(&[(BLOCKED, "deny")]), &s);
    apply(&mut t, &guard, &c10, 65_536 + 10, "generation 65546");
    t.expect("blocked at generation 65546", BLOCKED, &["tcp", "10.0.2.2", "80"], &eperm);
    let st = guard.status();
    t.check("status reports generation 65546", st.generation == 65_546 && st.error.is_empty(), &format!("{st:?}"));

    // 11. Nothing left to enforce: everything leaves the kernel.
    apply(&mut t, &guard, &Compiled::default(), 65_547, "empty");
    t.check("pins removed", !Path::new("/sys/fs/bpf/nfua-fw/maps/fw_cfg").exists(), "still pinned");
    t.expect("unblocked again", BLOCKED, &["tcp", "10.0.2.2", "80"], &not_eperm);

    println!("{}", if t.failed == 0 { "VMTEST PASS".to_string() } else { format!("VMTEST FAIL {}", t.failed) });
    i32::from(t.failed > 0)
}

fn main() {
    let mut args: Vec<String> = std::env::args().collect();
    // Started as the interpreter of a `#!` script: argv[1] is the script.
    if args.get(1).is_some_and(|a| a.ends_with(".sh")) {
        args.remove(1);
    }
    let code = match args.get(1).map(String::as_str) {
        Some("run") => run(),
        Some("probe") if args.get(2).map(String::as_str) == Some("recheck") => {
            let out = Command::new(BLOCKED).args(["probe", "tcp", "10.0.2.2", "80"]).output();
            let s = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            println!("{s}");
            0
        }
        Some("probe") => probe(&args[2..]),
        _ => {
            eprintln!("usage: appguard_vmtest run | probe KIND [ADDR PORT]");
            2
        }
    };
    std::process::exit(code);
}
