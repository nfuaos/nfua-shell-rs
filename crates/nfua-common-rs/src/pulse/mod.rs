//! Native Pulse protocol (v35) client: what `pactl` does, without a process per question.
//!
//! - [`wire`]: packet framing and the tagstruct codec.
//! - [`info`]: typed server, device and stream records.
//! - [`client`]: blocking [`Client`] and non-blocking, subscribed [`Session`].
//! - [`model`]: volume arithmetic that keeps the channel balance.
//! - [`fake`]: an in-process stand-in server for tests.
//!
//! Works against PulseAudio and pipewire-pulse alike; the property lists are the ones `pactl`
//! shows, so app keys and remembered routes stay the same.

pub mod client;
pub mod fake;
pub mod info;
pub mod model;
pub mod wire;

pub use client::{server_path, Client, Incoming, Reply, Request, Session, Snapshot, Target};
pub use info::{ServerInfo, SinkInfo, SinkInputInfo, SourceInfo, SourceOutputInfo};
pub use model::Vol;
pub use wire::{mask, EventKind, Facility, Proplist};

#[cfg(test)]
mod tests {
    use super::fake::{FakeServer, FakeState, TestDir};
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn server(tag: &str) -> (FakeServer, TestDir) {
        let dir = TestDir::new(tag).unwrap();
        let mut st = FakeState::typical();
        st.add_sink_input(10, "Player", "player", 1, 80);
        st.add_sink_input(11, "Чат", "voice-app", 2, 50);
        st.add_source_output(20, "Recorder", "rec", 3, 100);
        (FakeServer::start(&dir.path().join("native"), st).unwrap(), dir)
    }

    #[test]
    fn blocking_client_reads_and_writes() {
        let (srv, _d) = server("blocking");
        let mut c = Client::connect(srv.path(), "test", "io.github.nfuaos.test").unwrap();
        assert_eq!(c.version(), 35);
        let snap = c.snapshot().unwrap();
        assert_eq!(snap.server.default_sink, "spk");
        assert_eq!(snap.default_sink().unwrap().description, "Speakers");
        assert_eq!(snap.default_source().unwrap().name, "mic");
        assert_eq!(snap.sink_inputs.len(), 2);
        assert_eq!(snap.sink_inputs[1].props.get("application.name"), Some("Чат"));
        assert_eq!(snap.source_outputs[0].source, 3);

        let vol = Vol(snap.sinks[0].volume.clone()).scaled_to(30).0;
        c.act(Request::SetSinkVolume(Target::Name("spk".into()), vol)).unwrap();
        c.act(Request::SetSinkMute(Target::Index(1), false)).unwrap();
        c.act(Request::SetDefaultSink("hp".into())).unwrap();
        c.act(Request::MoveSinkInput(10, Target::Name("hp".into()))).unwrap();
        c.act(Request::SetSinkInputMute(11, true)).unwrap();
        c.act(Request::SetSourceOutputVolume(20, Vol::flat(2, 70).0)).unwrap();
        c.act(Request::SetSourceMute(Target::Name("@DEFAULT_SOURCE@".into()), true)).unwrap();
        c.act(Request::MoveSourceOutput(20, Target::Name("mic".into()))).unwrap();
        assert_eq!(
            srv.log(),
            [
                "set-sink-volume spk 30%",
                "set-sink-mute 1 0",
                "set-default-sink hp",
                "move-sink-input 10 hp",
                "set-sink-input-mute 11 1",
                "set-source-output-volume 20 70%",
                "set-source-mute @DEFAULT_SOURCE@ 1",
                "move-source-output 20 mic",
            ]
        );
        let st = srv.state();
        assert_eq!(st.server.default_sink, "hp");
        assert_eq!(st.sink_inputs[0].sink, 2);
        assert!(st.sources[0].mute);
        drop(st);

        let err = c.act(Request::MoveSinkInput(999, Target::Name("hp".into()))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        // The connection stays usable after a refused request.
        assert_eq!(c.sinks().unwrap().len(), 2);
    }

    #[test]
    fn session_pipelines_and_gets_events_without_polling() {
        let (srv, _d) = server("session");
        let m = mask::SINK | mask::SERVER;
        let mut s = Session::connect(srv.path(), "test", "io.github.nfuaos.test", m).unwrap();
        let t0 = Instant::now();
        let tags = s.send_all(&Snapshot::REQUESTS).unwrap();
        let mut snap = Snapshot::default();
        let mut got = 0;
        while got < tags.len() {
            for i in s.wait_for(*tags.last().unwrap(), Duration::from_secs(2)).unwrap() {
                if let Incoming::Reply { tag, result: Ok(r) } = i {
                    if tags.contains(&tag) {
                        assert!(snap.absorb(r));
                        got += 1;
                    }
                }
            }
        }
        let took = t0.elapsed();
        assert_eq!(snap.sinks.len(), 2);
        assert!(took < Duration::from_millis(200), "snapshot took {took:?}");

        // Idle: nothing to read.
        let mut pfd = libc::pollfd { fd: s.fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 50) }, 0);

        // Another client changes the volume: one event for the subscribed facility only.
        let mut other = Client::connect(srv.path(), "other", "x").unwrap();
        other.act(Request::SetSinkVolume(Target::Index(2), Vol::flat(2, 10).0)).unwrap();
        other.act(Request::SetSinkInputMute(10, true)).unwrap();
        // SAFETY: as above.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1);
        std::thread::sleep(Duration::from_millis(50));
        let evs = s.on_readable().unwrap();
        assert_eq!(
            evs,
            vec![Incoming::Event { facility: Facility::Sink, kind: EventKind::Change, index: 2 }]
        );

        // Wider mask: stream events arrive too.
        s.set_mask(m | mask::SINK_INPUT).unwrap();
        let tag = s.send(Request::ServerInfo).unwrap();
        s.wait_for(tag, Duration::from_secs(1)).unwrap();
        other.act(Request::SetSinkInputMute(10, false)).unwrap();
        let t = Instant::now();
        let mut seen = Vec::new();
        while seen.is_empty() && t.elapsed() < Duration::from_secs(1) {
            seen = s.on_readable().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(seen.contains(&Incoming::Event {
            facility: Facility::SinkInput,
            kind: EventKind::Change,
            index: 10
        }));

        // Server restart: the session sees EOF.
        srv.drop_clients();
        std::thread::sleep(Duration::from_millis(30));
        assert!(s.on_readable().is_err());
    }

    #[test]
    fn errors_come_back_per_request() {
        let (srv, _d) = server("errors");
        let mut s = Session::connect(srv.path(), "t", "t", 0).unwrap();
        let tags = s
            .send_all(&[
                Request::SetSinkInputVolume(404, Vol::flat(2, 5).0),
                Request::Sink(Target::Name("spk".into())),
            ])
            .unwrap();
        let got = s.wait_for(tags[1], Duration::from_secs(1)).unwrap();
        let mut res = got.into_iter().filter_map(|i| match i {
            Incoming::Reply { tag, result } => Some((tag, result)),
            _ => None,
        });
        assert_eq!(res.next(), Some((tags[0], Err(5))));
        let (t, r) = res.next().unwrap();
        assert_eq!(t, tags[1]);
        assert!(matches!(r, Ok(Reply::Sink(ref d)) if d.name == "spk"));
        assert_eq!(s.in_flight(), 0);
    }

    #[test]
    fn test_dirs_are_private_and_unpredictable() {
        use std::os::unix::fs::PermissionsExt;
        let a = TestDir::new("x").unwrap();
        let b = TestDir::new("x").unwrap();
        assert_ne!(a.path(), b.path());
        let mode = std::fs::metadata(a.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let p = a.path().to_path_buf();
        drop(a);
        assert!(!p.exists());
    }

    #[test]
    fn missing_server_is_an_error_not_a_hang() {
        let d = TestDir::new("missing").unwrap();
        let p = d.path().join("native");
        let t = Instant::now();
        assert!(Client::connect(&p, "t", "t").is_err());
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    /// Protocol conformance against a real, isolated pipewire-pulse (never the user's own): set
    /// `NFUA_PULSE_CONFORMANCE=/private/runtime/pulse/native` to a server started with a
    /// private `XDG_RUNTIME_DIR`, `HOME` and `XDG_STATE_HOME`.
    #[test]
    #[ignore]
    fn conformance_with_isolated_pipewire_pulse() {
        let Some(p) = std::env::var_os("NFUA_PULSE_CONFORMANCE") else { return };
        let p = PathBuf::from(p);
        assert!(!p.starts_with(format!("/run/user/{}", unsafe { libc::getuid() })), "not the real server");
        let mut c = Client::connect(&p, "conformance", "io.github.nfuaos.test").unwrap();
        assert_eq!(c.version(), 35);
        let snap = c.snapshot().unwrap();
        assert!(!snap.sinks.is_empty());
        let runs = 200;
        let t0 = Instant::now();
        for _ in 0..runs {
            c.snapshot().unwrap();
        }
        let mut s = Session::connect(&p, "conformance-s", "io.github.nfuaos.test", 0).unwrap();
        let t1 = Instant::now();
        for _ in 0..runs {
            let tags = s.send_all(&Snapshot::REQUESTS).unwrap();
            s.wait_for(tags[4], Duration::from_secs(2)).unwrap();
        }
        eprintln!(
            "pipelined snapshot: client {:?}/run, session {:?}/run",
            t0.elapsed() / runs,
            t1.elapsed() / runs
        );
        let sink = snap.sinks[0].clone();
        let orig = sink.volume.clone();
        c.act(Request::SetSinkVolume(Target::Index(sink.index), Vol(orig.clone()).scaled_to(37).0)).unwrap();
        c.act(Request::SetSinkMute(Target::Index(sink.index), true)).unwrap();
        let after = c.call(Request::Sink(Target::Index(sink.index))).unwrap();
        let Reply::Sink(after) = after else { panic!("{after:?}") };
        assert_eq!(Vol(after.volume.clone()).pct(), 37);
        assert!(after.mute);
        c.act(Request::SetSinkMute(Target::Index(sink.index), false)).unwrap();
        c.act(Request::SetSinkVolume(Target::Index(sink.index), orig)).unwrap();
        for si in &snap.sink_inputs {
            c.act(Request::SetSinkInputMute(si.index, true)).unwrap();
            c.act(Request::SetSinkInputMute(si.index, false)).unwrap();
            c.act(Request::SetSinkInputVolume(si.index, si.volume.clone())).unwrap();
            c.act(Request::MoveSinkInput(si.index, Target::Index(si.sink))).unwrap();
        }
        for so in &snap.source_outputs {
            c.act(Request::SetSourceOutputMute(so.index, so.mute)).unwrap();
            c.act(Request::SetSourceOutputVolume(so.index, so.volume.clone())).unwrap();
            c.act(Request::MoveSourceOutput(so.index, Target::Index(so.source))).unwrap();
        }
        let def = snap.server.default_sink.clone();
        c.act(Request::SetDefaultSink(def.clone())).unwrap();
        assert_eq!(c.server_info().unwrap().default_sink, def);
    }
}
