//! Microphone noise filters: PipeWire's builtin noise gate, or WebRTC noise suppression.
//!
//! Each filter runs as its own `pipewire -c <conf>` process in a transient user unit, so turning
//! it on or off never restarts the sound server and never glitches other audio. The filter
//! listens to the real microphone (pinned by name) and offers a new capture device; while it
//! runs, that device is the default input. Nothing is processed while no app records.
//!
//! Shared by the Sound app and the taskbar flyout (`#[path]`), like `routing.rs`. Every program
//! it runs comes from [`Runner`], so tests only ever reach their stand-ins.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{Map, Value};

/// Which filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Builtin `noisegate` of PipeWire's filter graph: silence below a threshold.
    Gate,
    /// `module-echo-cancel` with the WebRTC engine and its noise suppression. Echo cancellation
    /// cannot be switched off in PipeWire 1.6 (the engine has no such argument), so it uses the
    /// default output's monitor as reference and creates no extra output.
    Suppression,
}

impl Mode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Gate => "gate",
            Self::Suppression => "suppression",
        }
    }

    pub fn from_key(k: &str) -> Self {
        if k == "suppression" {
            Self::Suppression
        } else {
            Self::Gate
        }
    }

    /// Capture device the filter offers.
    pub fn source_node(self) -> &'static str {
        match self {
            Self::Gate => "nfua_mic_gate.source",
            Self::Suppression => "nfua_mic_ns.source",
        }
    }

    /// The filter's capture device for `node`, if it is one of ours.
    pub fn from_source_node(node: &str) -> Option<Self> {
        [Self::Gate, Self::Suppression].into_iter().find(|m| m.source_node() == node)
    }

    /// Name the sound server gives the filter's capture device (written into its config).
    pub fn device_description(self) -> &'static str {
        match self {
            Self::Gate => "Microphone (noise gate)",
            Self::Suppression => "Microphone (noise suppression)",
        }
    }

    /// [`Self::device_description`] in `locale` (Ukrainian or English).
    pub fn device_label(self, locale: &str) -> &'static str {
        match (self, locale == "uk") {
            (Self::Gate, true) => "Мікрофон (поріг шуму)",
            (Self::Suppression, true) => "Мікрофон (придушення шуму)",
            (m, false) => m.device_description(),
        }
    }

    /// Transient user unit the filter runs in.
    pub fn unit(self) -> &'static str {
        match self {
            Self::Gate => "nfua-mic-gate",
            Self::Suppression => "nfua-mic-ns",
        }
    }

    /// Full unit name, as given to `systemd-run --unit=` and to `systemctl`.
    pub fn unit_service(self) -> String {
        format!("{}.service", self.unit())
    }

    fn conf_name(self) -> &'static str {
        match self {
            Self::Gate => "mic-gate.conf",
            Self::Suppression => "mic-ns.conf",
        }
    }

    /// SPA plugin the filter needs, relative to the `spa-0.2` directory.
    fn plugin(self) -> &'static str {
        match self {
            Self::Gate => "filter-graph/libspa-filter-graph-plugin-builtin.so",
            Self::Suppression => "aec/libspa-aec-webrtc.so",
        }
    }
}

/// User settings (`~/.config/nfua/sound/micfx.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub mode: Mode,
    /// Gate opens above this level (dBFS) and closes below `close_db`.
    pub open_db: f32,
    pub close_db: f32,
    /// Default input before the filter took over, restored when it stops.
    pub previous_source: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { mode: Mode::Gate, open_db: -45.0, close_db: -50.0, previous_source: None }
    }
}

/// Directory of the Sound app's settings (`NFUA_SOUND_CONFIG` moves it, as for the routes).
pub fn config_dir() -> PathBuf {
    env::var_os("NFUA_SOUND_CONFIG")
        .filter(|v| !v.is_empty())
        .and_then(|v| PathBuf::from(v).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join("nfua").join("sound"))
}

pub fn settings_path(dir: &Path) -> PathBuf {
    dir.join("micfx.json")
}

pub fn load(dir: &Path) -> Settings {
    let m = config::read(&settings_path(dir));
    let d = Settings::default();
    let num = |k: &str, def: f32| {
        m.get(k)
            .and_then(Value::as_f64)
            .map_or(def, |v| (v as f32).clamp(-90.0, 0.0))
    };
    Settings {
        mode: m.get("mode").and_then(Value::as_str).map_or(d.mode, Mode::from_key),
        open_db: num("open_db", d.open_db),
        close_db: num("close_db", d.close_db),
        previous_source: m
            .get("previous_source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    }
}

pub fn save(dir: &Path, s: &Settings) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut m = Map::new();
    m.insert("mode".into(), Value::from(s.mode.key()));
    m.insert("open_db".into(), Value::from(s.open_db as f64));
    m.insert("close_db".into(), Value::from(s.close_db as f64));
    if let Some(p) = &s.previous_source {
        m.insert("previous_source".into(), Value::from(p.as_str()));
    }
    config::atomic_write_json(&settings_path(dir), &m)
}

/// Linear amplitude of a dBFS level (the gate's thresholds are linear, 0–1).
pub fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0).clamp(0.0, 1.0)
}

/// A node or device name safe to put in a PipeWire config string.
fn conf_safe(s: &str) -> Option<&str> {
    (!s.is_empty()
        && s.len() <= 256
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:@+".contains(&b)))
    .then_some(s)
}

/// The filter's PipeWire config, listening to the capture device `mic`.
pub fn conf_text(s: &Settings, mic: &str) -> Option<String> {
    let mic = conf_safe(mic)?;
    let base = "    { name = libpipewire-module-rt args = { nice.level = -11 } flags = [ ifexists nofail ] }\n    { name = libpipewire-module-protocol-native }\n    { name = libpipewire-module-client-node }\n    { name = libpipewire-module-adapter }\n";
    Some(match s.mode {
        Mode::Gate => {
            let open = db_to_linear(s.open_db);
            let close = db_to_linear(s.close_db.min(s.open_db));
            format!(
                "# Written by the Sound app: microphone noise gate.\ncontext.modules = [\n{base}    {{ name = libpipewire-module-filter-chain\n        args = {{\n            node.description = \"Microphone (noise gate)\"\n            media.name = \"Microphone (noise gate)\"\n            filter.graph = {{\n                nodes = [\n                    {{ type = builtin name = gate label = noisegate\n                      control = {{ \"Open Threshold\" = {open:.6} \"Close Threshold\" = {close:.6} \"Attack (s)\" = 0.005 \"Hold (s)\" = 0.2 \"Release (s)\" = 0.15 }} }}\n                ]\n            }}\n            audio.channels = 1\n            audio.position = [ MONO ]\n            capture.props = {{ node.name = \"nfua_mic_gate.capture\" node.passive = true target.object = \"{mic}\" }}\n            playback.props = {{ node.name = \"nfua_mic_gate.source\" media.class = Audio/Source node.description = \"Microphone (noise gate)\" }}\n        }}\n    }}\n]\n"
            )
        }
        Mode::Suppression => format!(
            "# Written by the Sound app: microphone noise suppression.\ncontext.modules = [\n{base}    {{ name = libpipewire-module-echo-cancel\n        args = {{\n            library.name = aec/libspa-aec-webrtc\n            monitor.mode = true\n            audio.channels = 1\n            audio.position = [ MONO ]\n            aec.args = {{ webrtc.noise_suppression = true webrtc.high_pass_filter = true webrtc.gain_control = false webrtc.voice_detection = false }}\n            capture.props = {{ node.name = \"nfua_mic_ns.capture\" node.passive = true target.object = \"{mic}\" }}\n            source.props = {{ node.name = \"nfua_mic_ns.source\" media.class = Audio/Source node.description = \"Microphone (noise suppression)\" }}\n            sink.props = {{ node.name = \"nfua_mic_ns.sink\" node.passive = true }}\n            playback.props = {{ node.name = \"nfua_mic_ns.playback\" node.passive = true }}\n        }}\n    }}\n]\n"
        ),
    })
}

/// SPA plugin directories (`SPA_PLUGIN_DIR`, then the usual library paths).
fn spa_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = env::var_os("SPA_PLUGIN_DIR")
        .map(|d| env::split_paths(&d).collect())
        .unwrap_or_default();
    for d in [
        "/usr/lib/x86_64-linux-gnu/spa-0.2",
        "/usr/lib/aarch64-linux-gnu/spa-0.2",
        "/usr/lib64/spa-0.2",
        "/usr/lib/spa-0.2",
    ] {
        v.push(PathBuf::from(d));
    }
    v
}

/// The filter's plugin is installed.
pub fn installed(mode: Mode) -> bool {
    spa_dirs().iter().any(|d| d.join(mode.plugin()).is_file())
}

/// RNNoise's LADSPA plugin (shown as "Not installed" until present; never installed for you).
pub fn rnnoise_installed() -> bool {
    let mut dirs: Vec<PathBuf> = env::var_os("LADSPA_PATH")
        .map(|d| env::split_paths(&d).collect())
        .unwrap_or_default();
    dirs.extend(["/usr/lib/ladspa", "/usr/local/lib/ladspa", "/usr/lib/x86_64-linux-gnu/ladspa"].map(PathBuf::from));
    dirs.iter().any(|d| d.join("librnnoise_ladspa.so").is_file())
}

/// What starting a filter needs from the sound server.
pub trait Sources {
    /// The capture device `name` is listed.
    fn has_source(&mut self, name: &str) -> bool;
    /// Make `name` the default input.
    fn make_default(&mut self, name: &str) -> Result<(), String>;
}

impl Sources for nfua_common_rs::pulse::Client {
    fn has_source(&mut self, name: &str) -> bool {
        self.snapshot().is_ok_and(|s| s.sources.iter().any(|d| d.name == name))
    }

    fn make_default(&mut self, name: &str) -> Result<(), String> {
        self.act(nfua_common_rs::pulse::Request::SetDefaultSource(name.to_string()))
            .map_err(|e| e.to_string())
    }
}

/// Commands run so far by a recording [`Runner`] (`systemctl --user stop …`).
pub type Calls = Arc<Mutex<Vec<String>>>;

/// Programs that start and stop the filter: `systemd-run` and `systemctl`.
#[derive(Clone)]
pub struct Runner {
    pub systemd_run: PathBuf,
    pub systemctl: PathBuf,
    /// Record the commands instead of running them (tests).
    record: Option<Calls>,
}

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runner")
            .field("systemd_run", &self.systemd_run)
            .field("systemctl", &self.systemctl)
            .field("recording", &self.record.is_some())
            .finish()
    }
}

impl PartialEq for Runner {
    fn eq(&self, o: &Self) -> bool {
        self.systemd_run == o.systemd_run && self.systemctl == o.systemctl && self.record.is_some() == o.record.is_some()
    }
}

/// Stand-in directory holding `systemd-run` and `systemctl` for tests.
pub const RUNNER_STANDIN: &str = "NFUA_MICFX_BIN_DIR";

/// How long [`Runner::start_ready`] waits for the filter's capture device.
pub const READY_TRIES: u32 = 50;
pub const READY_PAUSE: Duration = Duration::from_millis(60);

impl Runner {
    /// The stand-ins of `NFUA_MICFX_BIN_DIR`, else the real programs, but never in a test,
    /// harness or automated session, or when the caller does not allow it (dry run).
    pub fn find(allow_real: bool) -> Option<Self> {
        if let Some(d) = env::var_os(RUNNER_STANDIN).filter(|v| !v.is_empty()) {
            let d = PathBuf::from(d);
            return Some(Self::with_programs(d.join("systemd-run"), d.join("systemctl")));
        }
        if !allow_real || cfg!(test) || paths::in_test() || paths::in_automation() {
            return None;
        }
        Some(Self::with_programs("systemd-run".into(), "systemctl".into()))
    }

    pub fn with_programs(systemd_run: PathBuf, systemctl: PathBuf) -> Self {
        Self { systemd_run, systemctl, record: None }
    }

    /// A runner that only writes down what it would run.
    pub fn recording() -> (Self, Calls) {
        let calls = Calls::default();
        let r = Self { systemd_run: "systemd-run".into(), systemctl: "systemctl".into(), record: Some(Arc::clone(&calls)) };
        (r, calls)
    }

    fn run(&self, prog: &Path, args: &[&str]) -> Result<(), String> {
        if let Some(rec) = &self.record {
            let name = prog.file_name().map_or_else(|| prog.to_string_lossy(), |n| n.to_string_lossy());
            rec.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{name} {}", args.join(" ")));
            return Ok(());
        }
        let st = Command::new(prog)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("{} did not start ({e})", prog.display()))?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("{} failed ({st})", prog.display()))
        }
    }

    /// Write the config for `mic` and start the filter in its own user unit; returns the unit.
    pub fn start(&self, dir: &Path, s: &Settings, mic: &str) -> Result<String, String> {
        let text = conf_text(s, mic).ok_or_else(|| format!("unusable input device name {mic:?}"))?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let conf = dir.join(s.mode.conf_name());
        config::atomic_write_text(&conf, &text).map_err(|e| e.to_string())?;
        let conf_s = conf.to_string_lossy().into_owned();
        let unit = s.mode.unit_service();
        // A unit left over (failed, or running without its device) would block the name.
        self.clear(&unit);
        self.run(
            &self.systemd_run,
            &[
                "--user",
                "--collect",
                "--quiet",
                "--expand-environment=no",
                &format!("--unit={unit}"),
                "-p",
                "Restart=no",
                "--",
                "pipewire",
                "-c",
                &conf_s,
            ],
        )?;
        Ok(unit)
    }

    /// Start the filter, wait for its capture device (`tries` × `pause`) and make it the default
    /// input. When it does not show up or cannot become the default, the unit is stopped again.
    pub fn start_ready(
        &self,
        dir: &Path,
        s: &Settings,
        mic: &str,
        srv: &mut dyn Sources,
        tries: u32,
        pause: Duration,
    ) -> Result<(), String> {
        let unit = self.start(dir, s, mic)?;
        let node = s.mode.source_node();
        for _ in 0..tries {
            std::thread::sleep(pause);
            if srv.has_source(node) {
                return srv.make_default(node).inspect_err(|_| self.clear(&unit));
            }
        }
        self.clear(&unit);
        Err(format!("{node} did not appear"))
    }

    /// Stop `unit` and forget its failed state; nothing to do is fine.
    fn clear(&self, unit: &str) {
        let _ = self.run(&self.systemctl, &["--user", "stop", unit]);
        let _ = self.run(&self.systemctl, &["--user", "reset-failed", unit]);
    }

    /// Stop the filter by its unit name (also one whose device never showed up).
    pub fn stop(&self, mode: Mode) -> Result<(), String> {
        let unit = mode.unit_service();
        let r = self.run(&self.systemctl, &["--user", "stop", &unit]);
        let _ = self.run(&self.systemctl, &["--user", "reset-failed", &unit]);
        r
    }

    /// Stop every filter unit; errors only for `running` (the ones with a visible device).
    pub fn stop_all(&self, running: &[Mode]) -> Result<(), String> {
        let mut res = Ok(());
        for m in [Mode::Gate, Mode::Suppression] {
            if let Err(e) = self.stop(m) {
                if running.contains(&m) && res.is_ok() {
                    res = Err(e);
                }
            }
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_device_names_in_both_languages() {
        for m in [Mode::Gate, Mode::Suppression] {
            assert_eq!(Mode::from_source_node(m.source_node()), Some(m));
            assert_eq!(m.device_label("en"), m.device_description());
            let uk = m.device_label("uk");
            assert_ne!(uk, m.device_description());
            assert!(uk.starts_with("Мікрофон ("), "{uk}");
            // No letters that exist only in Russian.
            assert!(!uk.chars().any(|c| "\u{44b}\u{44d}\u{451}\u{44a}\u{42b}\u{42d}\u{401}\u{42a}".contains(c)), "{uk}");
            // The config names the device exactly as the label table expects.
            let conf = conf_text(&Settings { mode: m, ..Settings::default() }, "alsa_input.mic").unwrap();
            assert!(conf.contains(&format!("node.description = \"{}\"", m.device_description())), "{conf}");
        }
        assert_eq!(Mode::from_source_node("alsa_input.mic"), None);
    }

    #[test]
    fn levels_and_names() {
        assert!((db_to_linear(-45.0) - 0.005_623).abs() < 1e-5);
        assert!((db_to_linear(0.0) - 1.0).abs() < 1e-6);
        assert_eq!(db_to_linear(20.0), 1.0);
        assert_eq!(conf_safe("alsa_input.usb-Mic_123-00.mono-fallback"), Some("alsa_input.usb-Mic_123-00.mono-fallback"));
        assert_eq!(conf_safe("bad\" } ]"), None);
        assert_eq!(conf_safe(""), None);
    }

    #[test]
    fn configs_pin_the_microphone_and_name_the_new_input() {
        let gate = conf_text(&Settings::default(), "alsa_input.mic").unwrap();
        assert!(gate.contains("label = noisegate"));
        assert!(gate.contains("\"Open Threshold\" = 0.005623"));
        assert!(gate.contains("\"Close Threshold\" = 0.003162"));
        assert!(gate.contains("target.object = \"alsa_input.mic\""));
        assert!(gate.contains("node.name = \"nfua_mic_gate.source\""));
        assert!(gate.contains("node.passive = true"));
        let ns = conf_text(&Settings { mode: Mode::Suppression, ..Default::default() }, "alsa_input.mic").unwrap();
        assert!(ns.contains("webrtc.noise_suppression = true"));
        assert!(ns.contains("monitor.mode = true"), "no extra output device");
        assert!(ns.contains("node.name = \"nfua_mic_ns.source\""));
        assert!(conf_text(&Settings::default(), "x\" } ] { evil").is_none());
    }

    #[test]
    fn settings_round_trip_and_runner_stays_on_stand_ins() {
        let tmp = nfua_common_rs::pulse::fake::TestDir::new("micfx").unwrap();
        let dir = tmp.path().join("cfg");
        assert_eq!(load(&dir), Settings::default());
        let s = Settings {
            mode: Mode::Suppression,
            open_db: -40.0,
            close_db: -48.0,
            previous_source: Some("alsa_input.mic".into()),
        };
        save(&dir, &s).unwrap();
        assert_eq!(load(&dir), s);
        if env::var_os(RUNNER_STANDIN).is_none() {
            assert_eq!(Runner::find(true), None, "tests never run the real systemd-run");
        }

        // Stand-in programs log their arguments.
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for p in ["systemd-run", "systemctl"] {
            let f = bin.join(p);
            fs::write(&f, format!("#!/bin/sh\necho \"{p} $*\" >> '{}'\n", dir.join("calls").display())).unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let r = Runner::with_programs(bin.join("systemd-run"), bin.join("systemctl"));
        assert_eq!(r.start(&dir, &s, "alsa_input.mic").unwrap(), "nfua-mic-ns.service");
        r.stop(Mode::Suppression).unwrap();
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        let conf = dir.join("mic-ns.conf");
        assert!(conf.is_file());
        assert_eq!(
            calls,
            format!(
                "systemctl --user stop nfua-mic-ns.service\nsystemctl --user reset-failed nfua-mic-ns.service\nsystemd-run --user --collect --quiet --expand-environment=no --unit=nfua-mic-ns.service -p Restart=no -- pipewire -c {}\nsystemctl --user stop nfua-mic-ns.service\nsystemctl --user reset-failed nfua-mic-ns.service\n",
                conf.display()
            )
        );
        assert!(r.start(&dir, &s, "bad name\"").is_err());
    }

    /// A stand-in sound server: lists the filter's device after `appears_after` checks (never
    /// with `None`), and accepts or refuses it as the default.
    struct Srv {
        checks: u32,
        appears_after: Option<u32>,
        refuse: bool,
        default: Option<String>,
    }

    impl Sources for Srv {
        fn has_source(&mut self, _: &str) -> bool {
            self.checks += 1;
            self.appears_after.is_some_and(|n| self.checks > n)
        }

        fn make_default(&mut self, name: &str) -> Result<(), String> {
            if self.refuse {
                return Err("refused".into());
            }
            self.default = Some(name.to_string());
            Ok(())
        }
    }

    fn calls_of(c: &Calls) -> Vec<String> {
        c.lock().unwrap().clone()
    }

    #[test]
    fn a_filter_that_never_shows_up_is_stopped_again() {
        let tmp = nfua_common_rs::pulse::fake::TestDir::new("micfx-ready").unwrap();
        let dir = tmp.path().to_path_buf();
        let s = Settings::default();
        let stop = "systemctl --user stop nfua-mic-gate.service".to_string();

        let (r, calls) = Runner::recording();
        let mut srv = Srv { checks: 0, appears_after: None, refuse: false, default: None };
        let err = r.start_ready(&dir, &s, "alsa_input.mic", &mut srv, 5, Duration::ZERO).unwrap_err();
        assert!(err.contains("nfua_mic_gate.source"), "{err}");
        assert_eq!(srv.checks, 5);
        let log = calls_of(&calls);
        assert!(log.iter().any(|c| c.starts_with("systemd-run ") && c.contains("--unit=nfua-mic-gate.service")));
        assert_eq!(log[log.len() - 2..], [stop.clone(), "systemctl --user reset-failed nfua-mic-gate.service".into()]);

        // Shows up but cannot become the default: stopped too.
        let (r, calls) = Runner::recording();
        let mut srv = Srv { checks: 0, appears_after: Some(2), refuse: true, default: None };
        assert!(r.start_ready(&dir, &s, "alsa_input.mic", &mut srv, 5, Duration::ZERO).is_err());
        assert_eq!(calls_of(&calls).iter().rev().nth(1), Some(&stop));

        // Shows up: the default, and still running.
        let (r, calls) = Runner::recording();
        let mut srv = Srv { checks: 0, appears_after: Some(2), refuse: false, default: None };
        r.start_ready(&dir, &s, "alsa_input.mic", &mut srv, 5, Duration::ZERO).unwrap();
        assert_eq!(srv.default.as_deref(), Some("nfua_mic_gate.source"));
        assert!(calls_of(&calls).last().unwrap().starts_with("systemd-run "));

        // Off stops both units by name, whether or not their device is visible.
        let (r, calls) = Runner::recording();
        r.stop_all(&[]).unwrap();
        let log = calls_of(&calls);
        assert!(log.contains(&stop));
        assert!(log.contains(&"systemctl --user stop nfua-mic-ns.service".to_string()));
    }
}
