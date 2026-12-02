//! `--list --json` snapshot builder matching `nfua_resmon/listing.py`.

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::details;
use crate::firewall;
use crate::sampler::{Proc, Sampler, Want};

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn snapshot(tabs: &[String], interval: f64, filter_pids: Option<&HashSet<u32>>) -> Value {
    let mut s = Sampler::new(None, None);
    let mut want = Want::NONE;
    for t in tabs {
        want = want.union(Want::for_tab(t));
    }
    s.tick(want);
    std::thread::sleep(Duration::from_secs_f64(interval.clamp(0.2, 10.0)));
    s.tick(want);

    let mut procs: Vec<&Proc> = s.live_procs();
    procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then_with(|| a.pid.cmp(&b.pid)));

    let shown: Vec<&Proc> = match filter_pids {
        Some(flt) if !flt.is_empty() => procs.iter().copied().filter(|p| flt.contains(&p.pid)).collect(),
        _ => procs.clone(),
    };

    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let mut out = Map::new();
    out.insert("app".into(), json!("nfua-resmon"));
    out.insert("interval".into(), json!(interval));
    out.insert("time".into(), json!(now_epoch));
    out.insert("processes".into(), json!(procs.len()));
    out.insert(
        "filter".into(),
        match filter_pids {
            Some(flt) if !flt.is_empty() => {
                let mut v: Vec<u32> = flt.iter().copied().collect();
                v.sort_unstable();
                json!(v)
            }
            _ => Value::Null,
        },
    );

    let has_tab = |name: &str| tabs.iter().any(|t| t == name);

    if has_tab("overview") {
        out.insert(
            "overview".into(),
            json!({
                "cpu": {
                    "usage": r1(s.cpu_total),
                    "max_frequency": if s.freq_available { json!(r1(s.freq_pct)) } else { Value::Null },
                    "processes": shown.iter().map(|p| p.to_json()).collect::<Vec<_>>(),
                },
                "disk": {
                    "read_bps": r1(s.disk_total.0),
                    "write_bps": r1(s.disk_total.1),
                    "highest_active_time": r1(s.disk_busiest),
                },
                "network": {
                    "send_bps": r1(s.net_total.0),
                    "receive_bps": r1(s.net_total.1),
                },
                "memory": {
                    "hard_faults_per_s": r1(s.hard_faults),
                    "used_pct": r1(s.mem.used_pct),
                }
            }),
        );
    }

    if has_tab("cpu") {
        let svcs: Vec<Value> = details::services(&shown)
            .into_iter()
            .map(|r| {
                json!({
                    "name": r.name, "unit": r.unit, "pid": r.pid, "description": r.description,
                    "status": r.status, "group": r.group, "cpu": r1(r.cpu), "cpu_avg": r1(r.cpu_avg),
                    "image": r.image,
                })
            })
            .collect();
        let mut c = json!({
            "usage": r1(s.cpu_total),
            "kernel": r1(s.cpu_kernel),
            "cores": s.cpu_cores.iter().map(|&v| r1(v)).collect::<Vec<_>>(),
            "max_frequency": if s.freq_available { json!(r1(s.freq_pct)) } else { Value::Null },
            "processes": shown.iter().map(|p| p.to_json()).collect::<Vec<_>>(),
            "services": svcs,
        });
        if filter_pids.map(|f| !f.is_empty()).unwrap_or(false) {
            let mut hs = Vec::new();
            let mut ms = Vec::new();
            for p in &shown {
                let (h, _) = details::handles(p.pid, &p.image, &s.root);
                for x in h {
                    hs.push(json!({"pid": x.pid, "image": x.image, "fd": x.fd, "type": x.kind, "name": x.name}));
                }
                let (m, _) = details::modules(p.pid, &p.image, &s.root);
                for x in m {
                    ms.push(json!({"pid": x.pid, "image": x.image, "name": x.name, "version": x.version, "path": x.path, "size": x.size}));
                }
            }
            c["handles"] = json!(hs);
            c["modules"] = json!(ms);
        }
        out.insert("cpu".into(), c);
    }

    if has_tab("memory") {
        let mprocs: Vec<Value> = shown
            .iter()
            .map(|p| {
                json!({
                    "pid": p.pid,
                    "image": p.image,
                    "hard_faults": r2(p.faults),
                    "commit": p.commit,
                    "working_set": p.ws,
                    "shareable": p.share,
                    "private": p.priv_bytes,
                })
            })
            .collect();
        out.insert(
            "memory".into(),
            json!({
                "physical": s.mem.to_json(),
                "hard_faults_per_s": r1(s.hard_faults),
                "processes": mprocs,
            }),
        );
    }

    if has_tab("disk") {
        let dprocs: Vec<Value> = shown
            .iter()
            .filter(|p| p.rd + p.wr > 0.0)
            .map(|p| {
                json!({
                    "pid": p.pid, "image": p.image,
                    "read_bps": r1(p.rd), "write_bps": r1(p.wr), "total_bps": r1(p.rd + p.wr),
                })
            })
            .collect();
        let denied = shown.iter().filter(|p| p.io_ok == Some(false)).count();
        let files: Vec<Value> = s
            .file_activity
            .iter()
            .map(|f| {
                json!({
                    "pid": f.pid, "image": f.image, "file": f.file,
                    "read_bps": r1(f.read_bps), "write_bps": r1(f.write_bps), "total_bps": r1(f.total_bps),
                })
            })
            .collect();
        let storage: Vec<Value> = s
            .storage()
            .into_iter()
            .map(|st| {
                let ds = s.disks.get(&st.disk);
                json!({
                    "device": st.device, "disk": st.disk, "mount": st.mount, "fs": st.fs,
                    "total": st.total, "free": st.free,
                    "read_bps": ds.map(|d| r1(d.read_bps)).unwrap_or(0.0),
                    "write_bps": ds.map(|d| r1(d.write_bps)).unwrap_or(0.0),
                    "active": ds.map(|d| r1(d.active)).unwrap_or(0.0),
                    "queue": ds.map(|d| r1(d.queue)).unwrap_or(0.0),
                    "resp_ms": ds.map(|d| r1(d.resp_ms)).unwrap_or(0.0),
                    "in_flight": ds.map(|d| d.in_flight).unwrap_or(0),
                })
            })
            .collect();
        let mut disks_map = Map::new();
        for (n, d) in &s.disks {
            disks_map.insert(
                n.clone(),
                json!({
                    "read_bps": r2(d.read_bps), "write_bps": r2(d.write_bps),
                    "active": r2(d.active), "queue": r2(d.queue), "resp_ms": r2(d.resp_ms),
                    "in_flight": d.in_flight,
                }),
            );
        }
        out.insert(
            "disk".into(),
            json!({
                "processes": dprocs,
                "denied": denied,
                "files": files,
                "files_note": "From file positions of readable processes; positioned and mapped I/O and other users' processes are not seen without root.",
                "storage": storage,
                "disks": Value::Object(disks_map),
            }),
        );
    }

    if has_tab("network") {
        let fw = firewall::read();
        let nprocs: Vec<Value> = shown
            .iter()
            .filter(|p| p.net_s + p.net_r > 0.0)
            .map(|p| {
                json!({
                    "pid": p.pid, "image": p.image,
                    "send_bps": r1(p.net_s), "receive_bps": r1(p.net_r), "total_bps": r1(p.net_s + p.net_r),
                })
            })
            .collect();
        let keep = |pid: Option<u32>| -> bool {
            match filter_pids {
                Some(flt) if !flt.is_empty() => pid.map(|p| flt.contains(&p)).unwrap_or(false),
                _ => true,
            }
        };
        let activity: Vec<Value> = s
            .net_activity
            .iter()
            .filter(|a| keep(Some(a.pid)))
            .map(|a| {
                json!({
                    "pid": a.pid, "image": a.image, "address": a.address,
                    "send_bps": r1(a.send_bps), "receive_bps": r1(a.receive_bps), "total_bps": r1(a.total_bps),
                })
            })
            .collect();
        let tcp: Vec<Value> = s
            .conns
            .iter()
            .filter(|c| keep(c.pid))
            .map(|c| {
                json!({
                    "pid": c.pid, "image": c.image, "local": c.local, "lport": c.lport,
                    "remote": c.remote, "rport": c.rport, "state": c.state,
                    "send_bps": r1(c.send_bps), "receive_bps": r1(c.receive_bps),
                    "loss": c.loss.map(r1), "latency_ms": c.latency_ms.map(r1),
                    "total_sent": c.total_sent, "total_received": c.total_received,
                })
            })
            .collect();
        let listen: Vec<Value> = s
            .listen
            .iter()
            .filter(|l| keep(l.pid))
            .map(|l| {
                json!({
                    "pid": l.pid, "image": l.image, "address": l.address, "port": l.port,
                    "protocol": l.protocol, "family": l.family,
                    "firewall": firewall::status_of(Some(&fw), l.port, &l.protocol),
                })
            })
            .collect();
        let mut ad_map = Map::new();
        for (n, a) in &s.adapters {
            ad_map.insert(
                n.clone(),
                json!({
                    "send_bps": r2(a.send_bps), "recv_bps": r2(a.recv_bps),
                    "speed_Bps": a.speed_bps, "util": r2(a.util),
                }),
            );
        }
        out.insert(
            "network".into(),
            json!({
                "processes": nprocs,
                "activity": activity,
                "tcp": tcp,
                "listening": listen,
                "adapters": Value::Object(ad_map),
            }),
        );
    }

    out.insert(
        "cost_ms".into(),
        json!({
            "system_ms": r2(s.costs.system_ms),
            "procs_ms": r2(s.costs.procs_ms),
            "net_ms": r2(s.costs.net_ms),
            "files_ms": r2(s.costs.files_ms),
        }),
    );

    Value::Object(out)
}
