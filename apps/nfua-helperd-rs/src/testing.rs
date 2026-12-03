//! Stand-ins for the tests: a temporary root folder, a scripted polkit, a scripted runner.
//! Nothing here can reach the real system.

use crate::error::{HelperError, Kind, Result};
use crate::polkit::{Authority, Caller, Gate, Verdict};
use crate::runner::{Io, Output, Runner, Tool};
use crate::services::registry::{CallError, Dispatcher, Done};
use crate::services::{Bus, Event, Info, Service};
use crate::Config;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use zbus::message::Message;

static N: AtomicU32 = AtomicU32::new(0);

pub struct TempRoot(PathBuf);

pub fn temp_root(tag: &str) -> TempRoot {
    let dir = std::env::temp_dir().join(format!(
        "nfua-helperd-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).unwrap();
    TempRoot(dir)
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl TempRoot {
    pub fn config(&self) -> Config {
        Config::with_root(&self.0)
    }
    pub fn path(&self, p: &str) -> PathBuf {
        self.0.join(p.trim_start_matches('/'))
    }
    pub fn write(&self, p: &str, text: &str) {
        let f = self.path(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, text).unwrap();
    }
    pub fn read(&self, p: &str) -> String {
        fs::read_to_string(self.path(p)).unwrap_or_default()
    }
    pub fn link(&self, p: &str, target: &str) {
        let f = self.path(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, f).unwrap();
    }
    /// A link to a device, absolute but inside the fake root.
    fn dev_link(&self, p: &str, dev: &str) {
        self.link(p, self.path(&format!("/sys{dev}")).to_str().unwrap());
    }
    pub fn use_mapper_root(&self) {
        let dm = "/devices/virtual/block/dm-0";
        self.write(&format!("/sys{dm}/uevent"), "");
        self.dev_link("/sys/dev/block/253:0", dm);
        self.dev_link(&format!("/sys{dm}/slaves/nvme0n1p2"), &format!("{DISK}/nvme0n1p2"));
        self.write("/proc/1/mountinfo", "1 0 253:0 / / rw - ext4 /dev/mapper/root rw\n");
    }
}

pub const GPU: &str = "/devices/pci0000:00/0000:00:01.0/0000:01:00.0";
pub const DISK_PCI: &str = "/devices/pci0000:00/0000:00:02.0";
pub const DISK: &str = "/devices/pci0000:00/0000:00:02.0/nvme/nvme0/nvme0n1";
pub const NIC: &str = "/devices/pci0000:00/0000:00:03.0";
pub const SOUND: &str = "/devices/pci0000:00/0000:00:05.0";
pub const USB_KBD: &str = "/devices/pci0000:00/0000:00:04.0/usb1/1-1";
pub const USB_STICK: &str = "/devices/pci0000:00/0000:00:04.0/usb1/1-2";

/// A small PC: GPU behind a bridge, NVMe system drive, network card, sound card, USB keyboard and
/// a mounted USB stick.
pub fn fake_pc(tag: &str) -> TempRoot {
    let r = temp_root(tag);
    let dev = |path: &str, bus: &str, driver: &str, class: &str| {
        r.write(&format!("/sys{path}/uevent"), "");
        r.link(&format!("/sys{path}/subsystem"), &format!("/nowhere/bus/{bus}"));
        if !driver.is_empty() {
            let d = format!("/sys/bus/{bus}/drivers/{driver}");
            r.write(&format!("{d}/unbind"), "");
            r.link(&format!("/sys{path}/driver"), r.path(&d).to_str().unwrap());
        }
        if !class.is_empty() {
            r.write(&format!("/sys{path}/class"), class);
            r.write(&format!("/sys{path}/driver_override"), "(null)\n");
        }
    };
    r.write("/sys/bus/pci/drivers_probe", "");
    dev("/devices/pci0000:00/0000:00:01.0", "pci", "pcieport", "0x060400\n");
    dev(GPU, "pci", "gfx", "0x030000\n");
    r.write(&format!("/sys{GPU}/boot_vga"), "1\n");
    r.write(&format!("/sys{GPU}/drm/card0/card0-DP-1/status"), "connected\n");
    r.dev_link("/sys/class/drm/card0-DP-1", &format!("{GPU}/drm/card0/card0-DP-1"));
    r.dev_link("/sys/bus/pci/devices/0000:01:00.0", GPU);
    dev(DISK_PCI, "pci", "nvme", "0x010802\n");
    r.write(&format!("/sys{DISK}/nvme0n1p2/uevent"), "");
    r.dev_link("/sys/dev/block/259:2", &format!("{DISK}/nvme0n1p2"));
    dev(NIC, "pci", "netdrv", "0x020000\n");
    dev(SOUND, "pci", "snd", "0x040300\n");
    dev("/devices/pci0000:00/0000:00:04.0", "pci", "xhci", "0x0c0330\n");
    for (d, input) in [(USB_KBD, true), (USB_STICK, false)] {
        dev(d, "usb", "usb", "");
        r.write(&format!("/sys{d}/authorized"), "1\n");
        if input {
            r.write(&format!("/sys{d}/1-1:1.0/input/input5/uevent"), "");
            r.dev_link("/sys/class/input/input5", &format!("{d}/1-1:1.0/input/input5"));
            r.write("/run/udev/data/+input:input5", "E:ID_INPUT_KEYBOARD=1\n");
        }
    }
    r.write(&format!("/sys{USB_STICK}/block/sdb/sdb1/uevent"), "");
    r.dev_link("/sys/dev/block/8:17", &format!("{USB_STICK}/block/sdb/sdb1"));
    r.write(
        "/proc/1/mountinfo",
        "1 0 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n2 1 8:17 / /media/My\\040Stick rw - vfat /dev/sdb1 rw\n",
    );
    r.write("/proc/swaps", "Filename Type Size Used Priority\n");
    r.write("/proc/cmdline", "quiet\n");
    fs::create_dir_all(r.path("/etc/udev/rules.d")).unwrap();
    r
}

pub fn caller(pid: u32) -> Caller {
    Caller { sender: ":1.5".into(), uid: 1000, pid }
}

pub struct MockAuthority {
    answer: std::result::Result<Verdict, String>,
    pub asked: Mutex<Vec<(String, bool)>>,
}

impl MockAuthority {
    pub fn answering(answer: std::result::Result<Verdict, String>) -> Self {
        Self { answer, asked: Mutex::default() }
    }
}

impl Authority for MockAuthority {
    fn identify(&self, sender: &str) -> std::result::Result<Caller, String> {
        let uid = match sender {
            ":1.5" => 1000,
            ":1.6" => 1001,
            // Whoever runs the tests: for what depends on the owner of real files.
            ":1.7" => unsafe { libc::getuid() },
            _ => return Err("no such name".into()),
        };
        Ok(Caller { sender: sender.into(), uid, pid: 50 })
    }
    fn check(&self, _: &str, action: &str, interactive: bool) -> std::result::Result<Verdict, String> {
        self.asked.lock().unwrap().push((action.into(), interactive));
        self.answer.clone()
    }
}

pub struct OpenGate;
impl Gate for OpenGate {
    fn check(&self, _: &Caller) -> Result<()> {
        Ok(())
    }
}
pub struct ClosedGate;
impl Gate for ClosedGate {
    fn check(&self, _: &Caller) -> Result<()> {
        Err(HelperError::new(Kind::AutomationSession, "no"))
    }
}

/// Every way a change is refused, and the error kind of each.
pub type Refusal = (std::result::Result<Verdict, String>, Arc<dyn Gate>, &'static str);
pub fn refusals() -> [Refusal; 4] {
    [
        (Ok(Verdict::Denied), Arc::new(OpenGate), "NotAuthorized"),
        (Ok(Verdict::Dismissed), Arc::new(OpenGate), "Dismissed"),
        (Err("polkit is gone".into()), Arc::new(OpenGate), "NotAuthorized"),
        (Ok(Verdict::Authorized), Arc::new(ClosedGate), "AutomationSession"),
    ]
}

type Script = dyn Fn(Tool, &[&str]) -> std::result::Result<Output, String> + Send + Sync;

/// Records every call; the script decides the outcome.
pub struct MockRunner {
    pub calls: Mutex<Vec<(Tool, Vec<String>)>>,
    /// What the programs got on standard input.
    pub stdin: Mutex<Vec<String>>,
    /// Extra environment, `NAME=value`, of every call that had one.
    pub env: Mutex<Vec<String>>,
    script: Box<Script>,
}

pub fn ok(stdout: &str) -> std::result::Result<Output, String> {
    Ok(Output { ok: true, code: Some(0), stdout: stdout.into(), stderr: String::new() })
}
pub fn fail(stderr: &str) -> std::result::Result<Output, String> {
    Ok(Output { ok: false, code: Some(1), stdout: String::new(), stderr: stderr.into() })
}

impl MockRunner {
    pub fn new(
        script: impl Fn(Tool, &[&str]) -> std::result::Result<Output, String> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self { calls: Mutex::default(), stdin: Mutex::default(), env: Mutex::default(), script: Box::new(script) })
    }
    pub fn lines(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|(t, a)| format!("{t:?} {}", a.join(" "))).collect()
    }
}

impl Runner for MockRunner {
    /// A watcher gets the scripted output line by line, then one tick; a stop ends the program.
    fn run_io(&self, tool: Tool, args: &[&str], io: Io<'_>) -> std::result::Result<Output, String> {
        self.calls.lock().unwrap().push((tool, args.iter().map(|s| s.to_string()).collect()));
        self.stdin.lock().unwrap().extend(io.stdin.map(str::to_string));
        self.env.lock().unwrap().extend(io.env.iter().map(|(k, v)| format!("{k}={v}")));
        let mut out = (self.script)(tool, args)?;
        if let Some(w) = io.watch {
            let text = std::mem::take(&mut out.stdout);
            let mut stop = false;
            for l in text.split(['\n', '\r']) {
                stop |= w(Some(l));
            }
            if stop | w(None) {
                return Ok(Output { ok: false, code: None, ..out });
            }
        }
        Ok(out)
    }
}

/// Keeps the signals of a service as text.
pub struct MockBus {
    pub seen: Arc<Mutex<Vec<String>>>,
    pub here: AtomicBool,
}

impl MockBus {
    pub fn new(here: bool) -> Arc<Self> {
        Arc::new(Self { seen: Arc::default(), here: AtomicBool::new(here) })
    }
}

impl Bus for MockBus {
    fn emit(&self, _: &'static Info, event: Event<'_>) {
        self.seen.lock().unwrap().push(match event {
            Event::Progress { token, phase, percent, .. } => format!("{token} {phase} {percent}"),
            Event::Output { token, line } => format!("{token} output {line}"),
            Event::Step { token, phase, package, percent, .. } => format!("{token} step {phase} {package} {percent}"),
            Event::Question { token, qid, questions } => format!("{token} question {qid} {questions}"),
        });
    }
    fn has_name(&self, _: &str) -> bool {
        self.here.load(Ordering::Relaxed)
    }
}

/// A dispatcher with one service, a scripted polkit answer and an open gate.
pub struct Bench {
    pub disp: Arc<Dispatcher>,
    pub auth: Arc<MockAuthority>,
    path: &'static str,
    iface: &'static str,
}

impl Bench {
    pub fn new(cfg: &Config, service: Arc<dyn Service>) -> Self {
        Self::with(cfg, service, Ok(Verdict::Authorized), Arc::new(OpenGate))
    }
    pub fn with(
        cfg: &Config,
        service: Arc<dyn Service>,
        answer: std::result::Result<Verdict, String>,
        gate: Arc<dyn Gate>,
    ) -> Self {
        let info = service.info();
        let auth = Arc::new(MockAuthority::answering(answer));
        let disp = Arc::new(Dispatcher::new(cfg, vec![service], auth.clone(), gate));
        Self { disp, auth, path: info.path, iface: info.iface }
    }
    pub fn call_as<B>(&self, sender: &str, method: &str, body: &B) -> std::result::Result<Done, CallError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let msg = Message::method_call(self.path, method)
            .unwrap()
            .interface(self.iface)
            .unwrap()
            .sender(sender)
            .unwrap()
            .build(body)
            .unwrap();
        self.disp.handle(&msg)
    }
    pub fn call<B>(&self, method: &str, body: &B) -> std::result::Result<Done, CallError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.call_as(":1.5", method, body)
    }
    /// The reply text of a call that must work.
    pub fn text<B>(&self, method: &str, body: &B) -> String
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        match self.call(method, body) {
            Ok(Done { reply: crate::services::Reply::Text(s), .. }) => s,
            other => panic!("{method}: {other:?}"),
        }
    }
    /// `text`, read as JSON.
    pub fn json<B>(&self, method: &str, body: &B) -> serde_json::Value
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        serde_json::from_str(&self.text(method, body)).unwrap()
    }
    /// The error kind (last part of the error name) of a call that must fail.
    pub fn error<B>(&self, method: &str, body: &B) -> String
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let e = self.call(method, body).expect_err("the call must fail");
        e.name().rsplit('.').next().unwrap().to_string()
    }
}

/// Every file below a folder with its content, to prove that nothing changed.
pub fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() {
                todo.push(e.path());
            } else if t.is_file() {
                out.push((e.path(), fs::read(e.path()).unwrap()));
            }
        }
    }
    out.sort();
    out
}
