//! Input for the in-game Alt+Z bar, taken only while the bar is open.
//!
//! - With a readable keyboard under `/dev/input` (an `input`-group member, a seat ACL): kernel
//!   grabs (`EVIOCGRAB`) of every keyboard and pointer. The X server, and therefore the game (raw
//!   input included), receives nothing; no X11 window, no focus change, FLIP untouched.
//! - Without one (a standard account: the desktop's udev rule makes pointers readable, never
//!   keyboards): no kernel grab at all. A pointer grabbed without a keyboard would trap the mouse
//!   with no key able to free it. Instead an X11 keyboard grab (and a pointer grab when the game
//!   holds none) on the root window, with XInput2 raw events for keys, motion and clicks.
//! - While no bar is open no input device is open at all: zero fds, zero wake-ups.
//!
//! Never able to lock the user out:
//! - the grabs live on their own thread ([`InputOwner`]) with its own watchdog timer, so nothing
//!   the rest of the daemon does (encoders, GPU waits, disk writes) can hold a grab;
//! - the grab is taken only once no key or button is held (X saw every press *and* release),
//!   and released only once nothing is held again (no stuck keys);
//! - a device that cannot be ungrabbed is closed: the kernel drops a grab on the last close;
//! - `Drop` releases every grab, and a daemon crash returns input instantly the same way;
//! - the watchdog closes the bar when the game stops presenting (hung), after a minute without
//!   input, and a hard cap bounds any grab in time.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use nfua_capture_proto::ctl::CtlMap;
use nfua_capture_proto::sock;

pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const BTN_LEFT: u16 = 0x110;
pub const KEY_ESC: u16 = 1;
pub const KEY_TAB: u16 = 15;
pub const KEY_ENTER: u16 = 28;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_SPACE: u16 = 57;
pub const KEY_Z: u16 = 44;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_A: u16 = 30;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// Longest a grab may ever last.
pub const MAX_GRAB_NS: u64 = 120_000_000_000;
/// The bar closes when the game has not presented for this long.
pub const WATCHDOG_NS: u64 = 2_000_000_000;
/// The bar closes after this long without input.
pub const IDLE_NS: u64 = 60_000_000_000;
/// Watchdog period while the bar is open or a release is pending (no timer otherwise).
pub const TICK_NS: u64 = 500_000_000;
/// Retry period while a grab is refused for now (another X client holds the keyboard).
pub const ARM_TICK_NS: u64 = 50_000_000;
/// A grab still refused after this long is given up: the bar closes instead of staying open
/// with no input able to reach it.
pub const ARM_GIVE_UP_NS: u64 = 3_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub ty: u16,
    pub code: u16,
    pub value: i32,
}

/// An input device we may grab (real evdev nodes, or fakes in tests). Dropping it closes it.
pub trait InputDev {
    fn fd(&self) -> RawFd;
    /// `EAGAIN`: refused for now (someone else holds it briefly), try again; any other error:
    /// this device cannot be grabbed.
    fn set_grab(&self, on: bool) -> io::Result<()>;
    /// Any key or button currently held (`EVIOCGKEY` bitmap not all zero).
    fn anything_held(&self) -> io::Result<bool>;
    fn read_events(&self) -> io::Result<Vec<Event>>;
    /// Events already read off the fd into a userspace buffer (the fd will not signal them).
    fn pending(&self) -> bool {
        false
    }
}

/// What a device under `/dev/input` is to the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Keyboard,
    Pointer,
    /// Both at once (a keyboard with a trackpoint, some receivers).
    Both,
    Other,
}

impl Kind {
    pub fn has_keys(self) -> bool {
        matches!(self, Kind::Keyboard | Kind::Both)
    }
}

/// Which input the bar takes (pure). Kernel grabs only when at least one keyboard is readable:
/// then every keyboard and pointer found. With pointers alone, nothing from `/dev/input` (each
/// is closed here) and the X11 fallback instead (`None` from it: no input, the bar is driven with
/// `nfua-capture-ctl menu ...`).
pub fn choose_inputs<D>(found: Vec<(D, Kind)>, x11: impl FnOnce() -> Option<D>) -> Vec<D> {
    if found.iter().any(|(_, k)| k.has_keys()) {
        return found.into_iter().filter(|(_, k)| *k != Kind::Other).map(|(d, _)| d).collect();
    }
    drop(found);
    x11().into_iter().collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrabState {
    /// Not grabbing, devices idle (not polled: 0 wake-ups).
    Idle,
    /// Bar open, waiting for every key to be released before grabbing.
    Arming,
    Grabbed,
    /// Bar closed, waiting for every key to be released before ungrabbing.
    Releasing,
}

/// What the bar should do after input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Move(i32, i32),
    Click,
    Next,
    Prev,
    Activate,
    Close,
}

/// The device is gone (unplugged, or access revoked on a seat switch).
fn is_gone(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENODEV)
}

/// Outcome of [`Grabber::grab_all`].
enum Grab {
    Done,
    /// Refused for now (`EAGAIN`): nothing is held, try again on the next tick.
    Later,
    /// No device left to grab.
    Nothing,
}

pub struct Grabber<D: InputDev> {
    pub devs: Vec<D>,
    pub state: GrabState,
    grabbed_at: u64,
    /// When the current arming started (bounds grab retries).
    arming_since: u64,
    alt_held: bool,
    /// The grab stayed refused for [`ARM_GIVE_UP_NS`]: the bar should close.
    gave_up: bool,
    /// Fds of devices removed since the last [`Self::take_removed`] (already closed).
    removed: Vec<RawFd>,
}

impl<D: InputDev> Grabber<D> {
    pub fn new(devs: Vec<D>) -> Self {
        Self { devs, state: GrabState::Idle, grabbed_at: 0, arming_since: 0, alt_held: false, gave_up: false, removed: Vec::new() }
    }

    /// Idle: every device is closed (no fd stays open, nothing is polled, 0 wake-ups however
    /// fast the mouse reports). The next bar open scans afresh.
    fn go_idle(&mut self) {
        self.state = GrabState::Idle;
        self.removed.extend(self.devs.iter().map(|d| d.fd()));
        self.devs.clear();
    }

    /// `true` once after a grab was given up (see [`ARM_GIVE_UP_NS`]).
    pub fn take_gave_up(&mut self) -> bool {
        std::mem::take(&mut self.gave_up)
    }

    /// Fds to poll right now (none while idle).
    pub fn poll_fds(&self) -> Vec<RawFd> {
        if self.state == GrabState::Idle {
            Vec::new()
        } else {
            self.devs.iter().map(|d| d.fd()).collect()
        }
    }

    /// Swap in a fresh device list (only while idle: nothing is grabbed then).
    pub fn replace_devs(&mut self, devs: Vec<D>) -> bool {
        if self.state != GrabState::Idle {
            return false;
        }
        self.removed.extend(self.devs.iter().map(|d| d.fd()));
        self.devs = devs;
        true
    }

    /// Fds of the devices dropped since the last call. They are closed already, which also took
    /// them out of any epoll set.
    pub fn take_removed(&mut self) -> Vec<RawFd> {
        std::mem::take(&mut self.removed)
    }

    /// Drop a device; closing its fd also drops any grab it had.
    fn remove_at(&mut self, i: usize) {
        let d = self.devs.remove(i);
        self.removed.push(d.fd());
    }

    /// A device went away (`EPOLLHUP`/`EPOLLERR`, `ENODEV`): forget it and carry on with the rest.
    pub fn remove(&mut self, fd: RawFd, now: u64) {
        if let Some(i) = self.devs.iter().position(|d| d.fd() == fd) {
            self.remove_at(i);
        }
        if self.devs.is_empty() {
            self.go_idle();
        } else {
            self.step(now);
        }
    }

    /// Any key held on any device. A device that cannot be queried counts as "held" (we wait
    /// rather than risk a stuck key), unless it is gone: then it is removed.
    fn held(&mut self) -> bool {
        let mut held = false;
        let mut i = 0;
        while i < self.devs.len() {
            match self.devs[i].anything_held() {
                Ok(h) => {
                    held |= h;
                    i += 1;
                }
                Err(e) if is_gone(&e) => self.remove_at(i),
                Err(_) => {
                    held = true;
                    i += 1;
                }
            }
        }
        held
    }

    /// Ungrab every device. One that refuses is closed instead, so no grab can survive.
    fn release_all(&mut self) {
        let mut i = 0;
        while i < self.devs.len() {
            if self.devs[i].set_grab(false).is_err() {
                self.remove_at(i);
            } else {
                i += 1;
            }
        }
    }

    /// Grab every device, or none: when some refuse, the ones taken are released, the refusing
    /// ones dropped, and the rest tried again (at most once per device). A refusal "for now"
    /// (`EAGAIN`) keeps every device and asks for a later try.
    fn grab_all(&mut self) -> Grab {
        for _ in 0..=self.devs.len() {
            if self.devs.is_empty() {
                return Grab::Nothing;
            }
            let res: Vec<io::Result<()>> = self.devs.iter().map(|d| d.set_grab(true)).collect();
            if res.iter().all(|r| r.is_ok()) {
                return Grab::Done;
            }
            let later = res.iter().any(|r| r.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::EAGAIN)));
            for i in (0..self.devs.len()).rev() {
                let refused_for_good = res[i].as_ref().is_err_and(|e| e.raw_os_error() != Some(libc::EAGAIN));
                if refused_for_good || (res[i].is_ok() && self.devs[i].set_grab(false).is_err()) {
                    self.remove_at(i);
                }
            }
            if later {
                return if self.devs.is_empty() { Grab::Nothing } else { Grab::Later };
            }
        }
        Grab::Nothing
    }

    /// The bar opened.
    pub fn open(&mut self, now: u64) {
        if matches!(self.state, GrabState::Idle | GrabState::Releasing) {
            if self.devs.is_empty() {
                // Nothing to grab (none accessible): stay idle, the bar is driven by commands.
                self.go_idle();
                return;
            }
            if self.state == GrabState::Idle {
                self.arming_since = now;
            }
            self.state = GrabState::Arming;
            self.step(now);
        }
    }

    /// The bar closed.
    pub fn close(&mut self, now: u64) {
        match self.state {
            GrabState::Grabbed => {
                self.state = GrabState::Releasing;
                self.step(now);
            }
            GrabState::Arming => self.go_idle(),
            _ => {}
        }
    }

    /// Try again what may have been refused for now (the watchdog tick while arming).
    pub fn retry(&mut self, now: u64) {
        self.step(now);
    }

    /// Advance on a held-keys change (no timers).
    fn step(&mut self, now: u64) {
        let state = self.state;
        match state {
            GrabState::Arming if !self.held() => {
                match self.grab_all() {
                    Grab::Done => {}
                    Grab::Nothing => return self.go_idle(),
                    Grab::Later => {
                        if now.saturating_sub(self.arming_since) > ARM_GIVE_UP_NS {
                            self.gave_up = true;
                            self.go_idle();
                        }
                        return;
                    }
                }
                // A key pressed between the check and the grab: X saw that press, so it must
                // see the release too. Let go and wait for it.
                if self.held() {
                    self.release_all();
                    if self.devs.is_empty() {
                        self.go_idle();
                    }
                    return;
                }
                self.grabbed_at = now;
                self.alt_held = false;
                self.state = GrabState::Grabbed;
            }
            GrabState::Releasing if !self.held() => {
                self.release_all();
                self.go_idle();
            }
            _ => {}
        }
    }

    /// Release at once (watchdog, hard cap, shutdown). An orphan release reaching X is harmless.
    pub fn force_release(&mut self) {
        if matches!(self.state, GrabState::Grabbed | GrabState::Releasing) {
            self.release_all();
        }
        self.go_idle();
    }

    /// `true` when a grab has lasted too long.
    pub fn over_cap(&self, now: u64) -> bool {
        self.state == GrabState::Grabbed && now.saturating_sub(self.grabbed_at) > MAX_GRAB_NS
    }

    /// Readable device: read its events, advance the state, translate them while grabbed.
    pub fn on_readable(&mut self, fd: RawFd, now: u64) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(i) = self.devs.iter().position(|d| d.fd() == fd) else { return out };
        let evs = match self.devs[i].read_events() {
            Ok(e) => e,
            Err(_) => {
                // Gone or broken: polling it again would only spin.
                self.remove(fd, now);
                return out;
            }
        };
        if self.state == GrabState::Grabbed {
            let (mut dx, mut dy) = (0, 0);
            for e in &evs {
                match (e.ty, e.code, e.value) {
                    (EV_REL, REL_X, v) => dx += v,
                    (EV_REL, REL_Y, v) => dy += v,
                    (EV_KEY, KEY_LEFTALT | KEY_RIGHTALT, v) => self.alt_held = v != 0,
                    (EV_KEY, _, 0) => {}
                    (EV_KEY, BTN_LEFT, 1) => out.push(Action::Click),
                    // A right click closes, like Esc (the mouse alone can always leave).
                    (EV_KEY, BTN_RIGHT, 1) => out.push(Action::Close),
                    (EV_KEY, KEY_ESC, 1) => out.push(Action::Close),
                    (EV_KEY, KEY_Z, 1) if self.alt_held => out.push(Action::Close),
                    (EV_KEY, KEY_RIGHT | KEY_TAB, 1) => out.push(Action::Next),
                    (EV_KEY, KEY_LEFT, 1) => out.push(Action::Prev),
                    (EV_KEY, KEY_ENTER | KEY_SPACE, 1) => out.push(Action::Activate),
                    _ => {}
                }
            }
            if dx != 0 || dy != 0 {
                out.insert(0, Action::Move(dx, dy));
            }
        }
        if evs.iter().any(|e| e.ty == EV_KEY) {
            self.step(now);
        }
        out
    }
}

impl<D: InputDev> Drop for Grabber<D> {
    fn drop(&mut self) {
        self.force_release();
    }
}

// ---------------------------------------------------------------------------------------------
// The input owner: one thread holds the grabs and runs their watchdog
// ---------------------------------------------------------------------------------------------

/// Requests to the input thread.
pub enum InputCmd {
    /// The bar opened for the game behind `ctl` (its control page feeds the present watchdog).
    /// The thread answers with the number of devices it will grab.
    Open { ctl: Arc<CtlMap>, gen: u64, reply: Sender<usize> },
    /// The bar closed: release once every key is up.
    Close,
    /// Bar input that came another way (`nfua-capture-ctl menu ...`): not idle.
    Touch,
    /// Release now, keys held or not.
    ForceRelease,
    /// Release and end the thread.
    Quit,
}

/// What the input thread tells the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputNote {
    /// Bar input (never `Action::Close`: closing is reported as `Closed`).
    Action(Action),
    /// The input thread closed bar `gen` itself (Esc or Alt+Z, the game stopped presenting, no
    /// input for a minute, the hard cap): drop the bar and update the control pages.
    Closed { gen: u64 },
}

/// The daemon's handle on the input thread. Dropping it releases every grab and joins the thread.
pub struct InputOwner {
    cmds: Sender<InputCmd>,
    wake: Arc<OwnedFd>,
    notes: Receiver<InputNote>,
    notify: Arc<OwnedFd>,
    thread: Option<std::thread::JoinHandle<()>>,
}

const WAKE_TAG: u64 = u64::MAX;
const TIMER_TAG: u64 = u64::MAX - 1;

fn ep_add(ep: &OwnedFd, fd: RawFd, tag: u64) {
    let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: tag };
    unsafe { libc::epoll_ctl(ep.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
}

fn ep_del(ep: &OwnedFd, fd: RawFd) {
    unsafe { libc::epoll_ctl(ep.as_raw_fd(), libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) };
}

fn timer_set(t: &OwnedFd, period_ns: u64) {
    let ts = libc::timespec { tv_sec: (period_ns / 1_000_000_000) as i64, tv_nsec: (period_ns % 1_000_000_000) as i64 };
    let spec = libc::itimerspec { it_interval: ts, it_value: ts };
    unsafe { libc::timerfd_settime(t.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
}

impl InputOwner {
    /// Start the input thread. `scan` lists the devices to grab; it runs on that thread at every
    /// bar open while nothing is grabbed, so devices plugged in later are picked up.
    pub fn spawn<D, S>(scan: S) -> io::Result<InputOwner>
    where
        D: InputDev + 'static,
        S: FnMut() -> Vec<D> + Send + 'static,
    {
        let ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if ep < 0 {
            return Err(io::Error::last_os_error());
        }
        let ep = unsafe { OwnedFd::from_raw_fd(ep) };
        let tfd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK) };
        if tfd < 0 {
            return Err(io::Error::last_os_error());
        }
        let timer = unsafe { OwnedFd::from_raw_fd(tfd) };
        let wake = Arc::new(sock::eventfd()?);
        let notify = Arc::new(sock::eventfd()?);
        ep_add(&ep, wake.as_raw_fd(), WAKE_TAG);
        ep_add(&ep, timer.as_raw_fd(), TIMER_TAG);
        let (cmds, cmd_rx) = mpsc::channel();
        let (note_tx, notes) = mpsc::channel();
        let (w, n) = (wake.clone(), notify.clone());
        let thread = std::thread::Builder::new().name("nfua-capture-input".into()).spawn(move || {
            block_stop_signals();
            let mut t = Owner {
                ep,
                timer,
                wake: w,
                notify: n,
                cmds: cmd_rx,
                notes: note_tx,
                scan,
                grab: Grabber::new(Vec::new()),
                bar: None,
                polled: Vec::new(),
                tick_period: 0,
            };
            t.run();
        })?;
        Ok(InputOwner { cmds, wake, notes, notify, thread: Some(thread) })
    }

    /// The real thing: kernel grabs when a keyboard is readable, the X11 grab otherwise (see
    /// [`scan_bar_inputs`]).
    pub fn spawn_evdev() -> io::Result<InputOwner> {
        Self::spawn(scan_bar_inputs)
    }

    /// Readable when [`Self::notes`] has something: watch it in the daemon's epoll.
    pub fn notify_fd(&self) -> RawFd {
        self.notify.as_raw_fd()
    }

    fn send(&self, c: InputCmd) {
        if self.cmds.send(c).is_ok() {
            sock::ring(self.wake.as_raw_fd());
        }
    }

    /// Open bar `gen`; returns the number of devices that will be grabbed (`None`: the input
    /// thread did not answer in time).
    pub fn open(&self, ctl: Arc<CtlMap>, gen: u64) -> Option<usize> {
        let (reply, rx) = mpsc::channel();
        self.send(InputCmd::Open { ctl, gen, reply });
        rx.recv_timeout(Duration::from_millis(500)).ok()
    }

    pub fn close(&self) {
        self.send(InputCmd::Close);
    }

    pub fn touch(&self) {
        self.send(InputCmd::Touch);
    }

    pub fn force_release(&self) {
        self.send(InputCmd::ForceRelease);
    }

    /// Everything the input thread reported since the last call.
    pub fn notes(&self) -> Vec<InputNote> {
        sock::drain(self.notify.as_raw_fd());
        self.notes.try_iter().collect()
    }

    /// Release every grab and end the thread.
    pub fn quit(&mut self) {
        self.send(InputCmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for InputOwner {
    fn drop(&mut self) {
        self.quit();
    }
}

/// SIGTERM/SIGINT go to the daemon's main thread, which runs the orderly shutdown.
fn block_stop_signals() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// The open bar, as the watchdog sees it.
struct Bar {
    ctl: Arc<CtlMap>,
    gen: u64,
    last_input: u64,
}

/// State of the input thread.
struct Owner<D: InputDev, S: FnMut() -> Vec<D>> {
    ep: OwnedFd,
    timer: OwnedFd,
    wake: Arc<OwnedFd>,
    notify: Arc<OwnedFd>,
    cmds: Receiver<InputCmd>,
    notes: Sender<InputNote>,
    scan: S,
    grab: Grabber<D>,
    bar: Option<Bar>,
    /// Device fds in the epoll set.
    polled: Vec<RawFd>,
    /// Current watchdog timer period (0: off).
    tick_period: u64,
}

impl<D: InputDev, S: FnMut() -> Vec<D>> Owner<D, S> {
    fn run(&mut self) {
        let mut evs = [libc::epoll_event { events: 0, u64: 0 }; 16];
        loop {
            let n = unsafe { libc::epoll_wait(self.ep.as_raw_fd(), evs.as_mut_ptr(), evs.len() as i32, -1) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let now = crate::server::monotonic_ns();
            // Fds of devices replaced in this round may be reused by new ones: skip their events.
            let mut rescanned = false;
            for e in evs.iter().take(n as usize) {
                let (tag, flags) = (e.u64, e.events);
                match tag {
                    WAKE_TAG => {
                        sock::drain(self.wake.as_raw_fd());
                        loop {
                            match self.cmds.try_recv() {
                                Ok(c) => {
                                    if !self.on_cmd(c, now, &mut rescanned) {
                                        return;
                                    }
                                }
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => return,
                            }
                        }
                    }
                    TIMER_TAG => {
                        sock::drain(self.timer.as_raw_fd());
                        self.tick(now);
                    }
                    fd if !rescanned => {
                        let fd = fd as RawFd;
                        if flags & (libc::EPOLLHUP | libc::EPOLLERR) as u32 != 0 {
                            self.grab.remove(fd, now);
                        } else {
                            self.on_device(fd, now);
                        }
                    }
                    _ => {}
                }
            }
            self.drain_buffered(now);
            self.sync();
        }
        // Leaving for any reason: nothing stays grabbed.
        self.grab.force_release();
    }

    /// Events a device already read into memory (an X11 connection reading replies) never make
    /// its fd readable again: hand them over now.
    fn drain_buffered(&mut self, now: u64) {
        for _ in 0..8 {
            let Some(fd) = self.grab.devs.iter().find(|d| d.pending()).map(|d| d.fd()) else { return };
            self.on_device(fd, now);
        }
    }

    fn note(&self, n: InputNote) {
        if self.notes.send(n).is_ok() {
            sock::ring(self.notify.as_raw_fd());
        }
    }

    /// `false`: quit.
    fn on_cmd(&mut self, c: InputCmd, now: u64, rescanned: &mut bool) -> bool {
        match c {
            InputCmd::Open { ctl, gen, reply } => {
                if self.grab.state == GrabState::Idle {
                    let devs = (self.scan)();
                    self.grab.replace_devs(devs);
                    *rescanned = true;
                }
                self.bar = Some(Bar { ctl, gen, last_input: now });
                self.grab.open(now);
                let _ = reply.send(self.grab.devs.len());
            }
            InputCmd::Close => {
                self.bar = None;
                self.close_grab(now);
            }
            InputCmd::Touch => {
                if let Some(b) = self.bar.as_mut() {
                    b.last_input = now;
                }
            }
            InputCmd::ForceRelease => {
                self.bar = None;
                self.grab.force_release();
            }
            InputCmd::Quit => {
                self.bar = None;
                self.grab.force_release();
                return false;
            }
        }
        true
    }

    /// Start releasing; when keys are still down, the forced release comes one full tick later.
    fn close_grab(&mut self, now: u64) {
        self.grab.close(now);
        if self.grab.state == GrabState::Releasing {
            timer_set(&self.timer, TICK_NS);
            self.tick_period = TICK_NS;
        }
    }

    fn on_device(&mut self, fd: RawFd, now: u64) {
        for a in self.grab.on_readable(fd, now) {
            let Some(b) = self.bar.as_mut() else { break };
            b.last_input = now;
            if a == Action::Close {
                // Esc / Alt+Z: closed here, not by a round trip through the daemon.
                let gen = b.gen;
                self.bar = None;
                self.close_grab(now);
                self.note(InputNote::Closed { gen });
                break;
            }
            self.note(InputNote::Action(a));
        }
    }

    fn tick(&mut self, now: u64) {
        if self.grab.state == GrabState::Arming {
            self.grab.retry(now);
        }
        let gave_up = self.grab.take_gave_up();
        if let Some(b) = self.bar.as_ref() {
            let stalled = now.saturating_sub(b.ctl.stats.last_present_ns.load(std::sync::atomic::Ordering::Relaxed)) > WATCHDOG_NS;
            let idle = now.saturating_sub(b.last_input) > IDLE_NS;
            if stalled || idle || gave_up || self.grab.over_cap(now) {
                let gen = b.gen;
                self.bar = None;
                self.grab.force_release();
                self.note(InputNote::Closed { gen });
            }
        } else if self.grab.state != GrabState::Idle {
            // Releasing and the keys never came up within a tick: release anyway.
            self.grab.force_release();
        }
    }

    /// Bring the epoll set and the timer in line with the grab state.
    fn sync(&mut self) {
        let removed = self.grab.take_removed();
        self.polled.retain(|fd| !removed.contains(fd));
        let want = self.grab.poll_fds();
        for &fd in self.polled.iter().filter(|fd| !want.contains(fd)) {
            ep_del(&self.ep, fd);
        }
        self.polled.retain(|fd| want.contains(fd));
        for fd in want {
            if !self.polled.contains(&fd) {
                ep_add(&self.ep, fd, fd as u64);
                self.polled.push(fd);
            }
        }
        let period = if self.grab.state == GrabState::Arming {
            ARM_TICK_NS
        } else if self.bar.is_some() || self.grab.state != GrabState::Idle {
            TICK_NS
        } else {
            0
        };
        if period != self.tick_period {
            timer_set(&self.timer, period);
            self.tick_period = period;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Real evdev devices
// ---------------------------------------------------------------------------------------------

/// `_IOC(dir, 'E', nr, size)`
const fn ioc(dir: u64, nr: u64, size: u64) -> u64 {
    (dir << 30) | (size << 16) | ((b'E' as u64) << 8) | nr
}
const EVIOCGRAB: u64 = ioc(1, 0x90, 4);
const fn eviocgkey(len: u64) -> u64 {
    ioc(2, 0x18, len)
}
const fn eviocgbit(ev: u64, len: u64) -> u64 {
    ioc(2, 0x20 + ev, len)
}

pub struct EvdevDev {
    fd: OwnedFd,
}

impl EvdevDev {
    pub fn from_fd(fd: OwnedFd) -> Self {
        Self { fd }
    }

    fn bits(&self, req: u64, n: usize) -> Option<Vec<u8>> {
        let mut b = vec![0u8; n];
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), req as _, b.as_mut_ptr()) };
        (r >= 0).then_some(b)
    }

    /// A keyboard (letters and Esc), a pointer (relative axes and a left button), both, or
    /// neither.
    pub fn kind(&self) -> Kind {
        let keys = self.bits(eviocgbit(EV_KEY as u64, 96), 96).unwrap_or_default();
        let rel = self.bits(eviocgbit(EV_REL as u64, 2), 2).unwrap_or_default();
        classify(&keys, &rel)
    }
}

/// [`EvdevDev::kind`] on the `EVIOCGBIT` bitmaps (pure).
pub fn classify(keys: &[u8], rel: &[u8]) -> Kind {
    let has = |b: &[u8], i: u16| b.get(i as usize / 8).is_some_and(|x| x & (1 << (i % 8)) != 0);
    let kb = has(keys, KEY_A) && has(keys, KEY_Z) && has(keys, KEY_ESC);
    let ptr = has(rel, REL_X) && has(rel, REL_Y) && has(keys, BTN_LEFT);
    match (kb, ptr) {
        (true, true) => Kind::Both,
        (true, false) => Kind::Keyboard,
        (false, true) => Kind::Pointer,
        _ => Kind::Other,
    }
}

impl InputDev for EvdevDev {
    fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn set_grab(&self, on: bool) -> io::Result<()> {
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGRAB as _, on as libc::c_int) };
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn anything_held(&self) -> io::Result<bool> {
        self.bits(eviocgkey(96), 96).map(|b| b.iter().any(|&x| x != 0)).ok_or_else(io::Error::last_os_error)
    }

    fn read_events(&self) -> io::Result<Vec<Event>> {
        // struct input_event { timeval (16 bytes on 64-bit), u16 type, u16 code, s32 value }
        let mut buf = [0u8; 24 * 64];
        let mut out = Vec::new();
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n == 0 {
                break;
            }
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => break,
                    // Unplugged or revoked (ENODEV): report it once nothing is left to hand over.
                    _ if out.is_empty() => return Err(e),
                    _ => break,
                }
            }
            for e in buf[..n as usize].as_chunks::<24>().0 {
                out.push(Event {
                    ty: u16::from_ne_bytes([e[16], e[17]]),
                    code: u16::from_ne_bytes([e[18], e[19]]),
                    value: i32::from_ne_bytes([e[20], e[21], e[22], e[23]]),
                });
            }
        }
        Ok(out)
    }
}

/// Which input path the bar may use (`NFUA_CAPTURE_INPUT=auto|evdev|x11|none`, default auto).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPolicy {
    Auto,
    Evdev,
    X11,
    None,
}

pub fn input_policy(no_input: Option<&str>, input: Option<&str>) -> InputPolicy {
    // Test runs (`NFUA_CAPTURE_NO_INPUT=1`) never open a real input device: the bar is then
    // driven with `nfua-capture-ctl menu next/prev/activate` only.
    if no_input.is_some_and(|v| v.trim() == "1") {
        return InputPolicy::None;
    }
    match input.map(str::trim) {
        Some("evdev") => InputPolicy::Evdev,
        Some("x11") => InputPolicy::X11,
        Some("none") => InputPolicy::None,
        _ => InputPolicy::Auto,
    }
}

/// The bar's input, as the input thread drives it.
pub enum BarInput {
    Evdev(EvdevDev),
    X11(Box<XBarInput>),
}

impl InputDev for BarInput {
    fn fd(&self) -> RawFd {
        match self {
            BarInput::Evdev(d) => d.fd(),
            BarInput::X11(d) => d.fd(),
        }
    }
    fn set_grab(&self, on: bool) -> io::Result<()> {
        match self {
            BarInput::Evdev(d) => d.set_grab(on),
            BarInput::X11(d) => d.set_grab(on),
        }
    }
    fn anything_held(&self) -> io::Result<bool> {
        match self {
            BarInput::Evdev(d) => d.anything_held(),
            BarInput::X11(d) => d.anything_held(),
        }
    }
    fn read_events(&self) -> io::Result<Vec<Event>> {
        match self {
            BarInput::Evdev(d) => d.read_events(),
            BarInput::X11(d) => d.read_events(),
        }
    }
    fn pending(&self) -> bool {
        match self {
            BarInput::Evdev(d) => d.pending(),
            BarInput::X11(d) => d.pending(),
        }
    }
}

/// Scan at bar open: kernel grabs when a keyboard is readable, the X11 grab otherwise; never a
/// pointer grabbed without a keyboard.
pub fn scan_bar_inputs() -> Vec<BarInput> {
    let policy = input_policy(std::env::var("NFUA_CAPTURE_NO_INPUT").ok().as_deref(), std::env::var("NFUA_CAPTURE_INPUT").ok().as_deref());
    let x11 = || XBarInput::connect().map(|x| BarInput::X11(Box::new(x)));
    match policy {
        InputPolicy::None => Vec::new(),
        InputPolicy::X11 => x11().into_iter().collect(),
        InputPolicy::Evdev => choose_inputs(classified_evdev(), || None).into_iter().map(BarInput::Evdev).collect(),
        InputPolicy::Auto => {
            let found = classified_evdev().into_iter().map(|(d, k)| (BarInput::Evdev(d), k)).collect();
            choose_inputs(found, x11)
        }
    }
}

/// Every readable `/dev/input/event*` with what it is (devices of no use are closed here).
pub fn classified_evdev() -> Vec<(EvdevDev, Kind)> {
    let mut out = Vec::new();
    for d in open_accessible_devices() {
        let k = d.kind();
        out.push((d, k));
    }
    out
}

/// Open the keyboards and pointers that are readable by this user (an `input`-group member or a
/// seat ACL). Use [`scan_bar_inputs`]: it never grabs a pointer without a keyboard.
pub fn open_accessible_devices() -> Vec<EvdevDev> {
    let Ok(rd) = std::fs::read_dir("/dev/input") else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().starts_with("event") {
            continue;
        }
        let Ok(c) = std::ffi::CString::new(e.path().as_os_str().as_encoded_bytes()) else { continue };
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            continue;
        }
        let d = EvdevDev::from_fd(unsafe { OwnedFd::from_raw_fd(fd) });
        if d.kind() != Kind::Other {
            out.push(d);
        }
    }
    out
}

pub use crate::xinput::XBarInput;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct FakeState {
        grabbed: bool,
        held: bool,
        queue: Vec<Event>,
        grab_calls: Vec<bool>,
        /// errno for the next `set_grab(true)` / `set_grab(false)` / `anything_held` / read.
        grab_err: Option<i32>,
        ungrab_err: Option<i32>,
        held_err: Option<i32>,
        read_err: Option<i32>,
        /// Report "held" right after a successful grab (a press racing the grab).
        press_on_grab: bool,
        closed: bool,
    }

    struct Fake(Rc<RefCell<FakeState>>, RawFd);

    impl InputDev for Fake {
        fn fd(&self) -> RawFd {
            self.1
        }
        fn set_grab(&self, on: bool) -> io::Result<()> {
            let mut s = self.0.borrow_mut();
            s.grab_calls.push(on);
            if let Some(e) = if on { s.grab_err } else { s.ungrab_err } {
                return Err(io::Error::from_raw_os_error(e));
            }
            s.grabbed = on;
            if on && s.press_on_grab {
                s.press_on_grab = false;
                s.held = true;
            }
            Ok(())
        }
        fn anything_held(&self) -> io::Result<bool> {
            let s = self.0.borrow();
            match s.held_err {
                Some(e) => Err(io::Error::from_raw_os_error(e)),
                None => Ok(s.held),
            }
        }
        fn read_events(&self) -> io::Result<Vec<Event>> {
            let mut s = self.0.borrow_mut();
            match s.read_err {
                Some(e) => Err(io::Error::from_raw_os_error(e)),
                None => Ok(std::mem::take(&mut s.queue)),
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            // Like closing an evdev fd: the kernel drops the grab with it.
            let mut s = self.0.borrow_mut();
            s.closed = true;
            s.grabbed = false;
        }
    }

    fn ev(ty: u16, code: u16, value: i32) -> Event {
        Event { ty, code, value }
    }

    fn rig() -> (Grabber<Fake>, Rc<RefCell<FakeState>>) {
        let st = Rc::new(RefCell::new(FakeState::default()));
        (Grabber::new(vec![Fake(st.clone(), 7)]), st)
    }

    fn rig_n(n: usize) -> (Grabber<Fake>, Vec<Rc<RefCell<FakeState>>>) {
        let sts: Vec<_> = (0..n).map(|_| Rc::new(RefCell::new(FakeState::default()))).collect();
        let devs = sts.iter().enumerate().map(|(i, s)| Fake(s.clone(), 10 + i as RawFd)).collect();
        (Grabber::new(devs), sts)
    }

    #[test]
    fn grabs_only_after_alt_z_is_released() {
        let (mut g, st) = rig();
        st.borrow_mut().held = true; // Alt and Z still down when the hotkey fired
        g.open(0);
        assert_eq!(g.state, GrabState::Arming);
        assert!(!st.borrow().grabbed, "never grab with keys held: X must see their release");
        assert_eq!(g.poll_fds(), vec![7], "only now are the devices polled");
        st.borrow_mut().held = false;
        st.borrow_mut().queue = vec![ev(EV_KEY, KEY_Z, 0), ev(EV_KEY, KEY_LEFTALT, 0)];
        g.on_readable(7, 1);
        assert_eq!(g.state, GrabState::Grabbed);
        assert!(st.borrow().grabbed);
    }

    #[test]
    fn ungrab_waits_for_release_and_drop_always_releases() {
        let (mut g, st) = rig();
        g.open(0);
        assert_eq!(g.state, GrabState::Grabbed);
        st.borrow_mut().held = true; // Esc still down
        g.close(1);
        assert_eq!(g.state, GrabState::Releasing);
        assert!(st.borrow().grabbed, "keep the grab until Esc is up: no orphan press reaches the game");
        st.borrow_mut().held = false;
        st.borrow_mut().queue = vec![ev(EV_KEY, KEY_ESC, 0)];
        g.on_readable(7, 2);
        assert_eq!(g.state, GrabState::Idle);
        assert!(!st.borrow().grabbed);
        assert!(g.poll_fds().is_empty(), "idle: zero wake-ups");
        assert!(g.devs.is_empty() && st.borrow().closed, "idle: the device is closed, not just ungrabbed");
        assert_eq!(g.take_removed(), vec![7]);
        // Drop in any state releases.
        let (g, st) = rig();
        let mut g = g;
        g.open(3);
        assert!(st.borrow().grabbed);
        drop(g);
        assert_eq!(st.borrow().grab_calls.last(), Some(&false), "Drop is a fail-safe ungrab");
        assert!(st.borrow().closed);
    }

    /// Every way back to idle closes every device: nothing open, nothing polled.
    #[test]
    fn every_idle_path_closes_every_device() {
        let all_closed = |sts: &[Rc<RefCell<FakeState>>]| sts.iter().all(|s| s.borrow().closed && !s.borrow().grabbed);
        // close() after the grab, keys up.
        let (mut g, sts) = rig_n(3);
        g.open(0);
        assert_eq!(g.state, GrabState::Grabbed);
        g.close(1);
        assert!(g.devs.is_empty() && all_closed(&sts));
        // close() while still arming (a key held since the hotkey).
        let (mut g, sts) = rig_n(2);
        sts[0].borrow_mut().held = true;
        g.open(0);
        g.close(1);
        assert_eq!(g.state, GrabState::Idle);
        assert!(g.devs.is_empty() && all_closed(&sts));
        assert!(sts.iter().all(|s| s.borrow().grab_calls.is_empty()), "never grabbed");
        // Releasing, then the last key comes up.
        let (mut g, sts) = rig_n(2);
        g.open(0);
        sts[1].borrow_mut().held = true;
        g.close(1);
        assert_eq!(g.state, GrabState::Releasing);
        assert_eq!(g.devs.len(), 2, "still grabbed until the key is up");
        sts[1].borrow_mut().held = false;
        sts[1].borrow_mut().queue = vec![ev(EV_KEY, KEY_ESC, 0)];
        g.on_readable(11, 2);
        assert!(g.devs.is_empty() && all_closed(&sts));
        // force_release (watchdog, hard cap, game gone) from every state.
        for keys_held in [false, true] {
            let (mut g, sts) = rig_n(2);
            sts[0].borrow_mut().held = keys_held;
            g.open(0);
            g.force_release();
            assert!(g.devs.is_empty() && all_closed(&sts), "held={keys_held}");
            assert!(g.poll_fds().is_empty());
        }
        // A bar opened with nothing accessible stays idle with nothing open.
        let mut g: Grabber<Fake> = Grabber::new(Vec::new());
        g.open(0);
        assert_eq!(g.state, GrabState::Idle);
    }

    #[test]
    fn a_grab_refused_for_now_is_retried_then_given_up() {
        // The X keyboard is held by another client a moment longer (EAGAIN): keep the device,
        // stay arming, grab on a later try.
        let (mut g, st) = rig();
        st.borrow_mut().grab_err = Some(libc::EAGAIN);
        g.open(0);
        assert_eq!(g.state, GrabState::Arming);
        assert_eq!(g.devs.len(), 1, "not dropped: only busy for now");
        st.borrow_mut().grab_err = None;
        g.retry(ARM_TICK_NS);
        assert_eq!(g.state, GrabState::Grabbed);
        assert!(!g.take_gave_up());
        // Still refused after ARM_GIVE_UP_NS: given up, closed, reported once.
        let (mut g, st) = rig();
        st.borrow_mut().grab_err = Some(libc::EAGAIN);
        g.open(0);
        g.retry(ARM_GIVE_UP_NS);
        assert_eq!(g.state, GrabState::Arming);
        g.retry(ARM_GIVE_UP_NS + 1);
        assert_eq!(g.state, GrabState::Idle);
        assert!(st.borrow().closed && g.devs.is_empty());
        assert!(g.take_gave_up());
        assert!(!g.take_gave_up());
        // One refusing for now, the other taken: the taken one is let go meanwhile.
        let (mut g, sts) = rig_n(2);
        sts[1].borrow_mut().grab_err = Some(libc::EAGAIN);
        g.open(0);
        assert_eq!(g.state, GrabState::Arming);
        assert!(!sts[0].borrow().grabbed, "no half grab while waiting");
        assert_eq!(g.devs.len(), 2);
    }

    #[test]
    fn a_pointer_is_never_grabbed_without_a_keyboard() {
        let mk = |fd| {
            let st = Rc::new(RefCell::new(FakeState::default()));
            (Fake(st.clone(), fd), st)
        };
        // The live case: the desktop's udev rule makes the mouse readable, keyboards are not.
        let (mouse, mouse_st) = mk(3);
        let (x, _) = mk(40);
        let got = choose_inputs(vec![(mouse, Kind::Pointer)], || Some(x));
        assert_eq!(got.iter().map(|d| d.fd()).collect::<Vec<_>>(), vec![40], "the X11 grab instead");
        assert!(mouse_st.borrow().closed, "the mouse fd is closed at once, never grabbed");
        assert!(mouse_st.borrow().grab_calls.is_empty());
        // No X server either: no input at all (the bar is driven with commands), still no grab.
        let (mouse, mouse_st) = mk(3);
        let got = choose_inputs(vec![(mouse, Kind::Pointer)], || None);
        assert!(got.is_empty() && mouse_st.borrow().closed);
        // With a keyboard readable: kernel grabs of keyboards and pointers, no X11.
        let (kb, _) = mk(4);
        let (mouse, _) = mk(5);
        let (junk, junk_st) = mk(6);
        let got = choose_inputs(vec![(kb, Kind::Keyboard), (mouse, Kind::Pointer), (junk, Kind::Other)], || panic!("no X11 with a keyboard"));
        assert_eq!(got.iter().map(|d| d.fd()).collect::<Vec<_>>(), vec![4, 5]);
        assert!(junk_st.borrow().closed);
        // A keyboard with a pointing stick counts as a keyboard.
        let (both, _) = mk(8);
        assert_eq!(choose_inputs(vec![(both, Kind::Both)], || None).len(), 1);
        // Nothing at all: X11.
        let (x, _) = mk(41);
        assert_eq!(choose_inputs(Vec::new(), || Some(x)).len(), 1);
    }

    #[test]
    fn device_classes_from_their_bitmaps() {
        let set = |bits: &[u16], n: usize| {
            let mut b = vec![0u8; n];
            for &i in bits {
                b[i as usize / 8] |= 1 << (i % 8);
            }
            b
        };
        let kb = set(&[KEY_ESC, KEY_A, KEY_Z, KEY_ENTER], 96);
        let mouse = set(&[BTN_LEFT, BTN_RIGHT], 96);
        let rel = set(&[REL_X, REL_Y], 2);
        assert_eq!(classify(&kb, &[0, 0]), Kind::Keyboard);
        assert_eq!(classify(&mouse, &rel), Kind::Pointer);
        let both: Vec<u8> = kb.iter().zip(&mouse).map(|(a, b)| a | b).collect();
        assert_eq!(classify(&both, &rel), Kind::Both);
        // Media keys / power buttons, and a mouse's extra "keyboard" node without letters.
        assert_eq!(classify(&set(&[KEY_ENTER], 96), &[0, 0]), Kind::Other);
        assert_eq!(classify(&mouse, &[0, 0]), Kind::Other, "buttons without motion");
        assert_eq!(classify(&[], &[]), Kind::Other);
    }

    #[test]
    fn input_policy_from_the_environment() {
        assert_eq!(input_policy(None, None), InputPolicy::Auto);
        assert_eq!(input_policy(Some("1"), Some("x11")), InputPolicy::None, "test runs never touch input");
        assert_eq!(input_policy(Some("0"), Some("x11")), InputPolicy::X11);
        assert_eq!(input_policy(None, Some("evdev")), InputPolicy::Evdev);
        assert_eq!(input_policy(None, Some("none")), InputPolicy::None);
        assert_eq!(input_policy(None, Some("junk")), InputPolicy::Auto);
    }

    #[test]
    fn right_click_closes_like_esc() {
        let (mut g, st) = rig();
        g.open(0);
        st.borrow_mut().queue = vec![ev(EV_KEY, BTN_RIGHT, 1)];
        assert_eq!(g.on_readable(7, 1), vec![Action::Close]);
    }

    #[test]
    fn input_translates_while_grabbed() {
        let (mut g, st) = rig();
        g.open(0);
        st.borrow_mut().queue = vec![ev(EV_REL, REL_X, 5), ev(EV_REL, REL_Y, -2), ev(EV_REL, REL_X, 1), ev(EV_KEY, BTN_LEFT, 1)];
        assert_eq!(g.on_readable(7, 1), vec![Action::Move(6, -2), Action::Click]);
        st.borrow_mut().queue = vec![ev(EV_KEY, KEY_RIGHT, 1), ev(EV_KEY, KEY_ENTER, 1), ev(EV_KEY, KEY_Z, 1)];
        assert_eq!(g.on_readable(7, 2), vec![Action::Next, Action::Activate], "Z alone is not Alt+Z");
        st.borrow_mut().queue = vec![ev(EV_KEY, KEY_LEFTALT, 1), ev(EV_KEY, KEY_Z, 1)];
        assert_eq!(g.on_readable(7, 3), vec![Action::Close]);
    }

    #[test]
    fn watchdog_paths_release_immediately() {
        let (mut g, st) = rig();
        g.open(0);
        assert!(!g.over_cap(MAX_GRAB_NS));
        assert!(g.over_cap(MAX_GRAB_NS + 1));
        st.borrow_mut().held = true;
        g.force_release();
        assert_eq!(g.state, GrabState::Idle);
        assert!(!st.borrow().grabbed, "forced release ignores held keys");
        // Closing before the grab was taken never grabs.
        let (mut g2, st2) = rig();
        st2.borrow_mut().held = true;
        g2.open(0);
        g2.close(1);
        assert_eq!(g2.state, GrabState::Idle);
        assert!(st2.borrow().grab_calls.is_empty());
    }

    #[test]
    fn unknown_held_state_never_grabs() {
        struct Broken;
        impl InputDev for Broken {
            fn fd(&self) -> RawFd {
                9
            }
            fn set_grab(&self, _: bool) -> io::Result<()> {
                panic!("must not grab a device whose key state is unknown")
            }
            fn anything_held(&self) -> io::Result<bool> {
                Err(io::Error::from(io::ErrorKind::Other))
            }
            fn read_events(&self) -> io::Result<Vec<Event>> {
                Ok(vec![])
            }
        }
        let mut g = Grabber::new(vec![Broken]);
        g.open(0);
        assert_eq!(g.state, GrabState::Arming);
        g.state = GrabState::Idle; // avoid Drop calling set_grab on the panicking fake
    }

    #[test]
    fn unplugged_devices_are_removed() {
        // EVIOCGKEY says ENODEV: removed, not "held" forever; the others still get grabbed.
        let (mut g, sts) = rig_n(2);
        sts[0].borrow_mut().held_err = Some(libc::ENODEV);
        g.open(0);
        assert_eq!(g.state, GrabState::Grabbed);
        assert_eq!(g.devs.len(), 1);
        assert!(sts[0].borrow().closed && sts[1].borrow().grabbed);
        assert_eq!(g.take_removed(), vec![10]);

        // A read error (ENODEV) removes the device instead of polling it again.
        sts[1].borrow_mut().read_err = Some(libc::ENODEV);
        assert!(g.on_readable(11, 1).is_empty());
        assert!(g.devs.is_empty() && sts[1].borrow().closed);
        assert_eq!(g.state, GrabState::Idle, "nothing left to grab");
        assert_eq!(g.take_removed(), vec![11]);

        // EPOLLHUP on one of two while arming: the other is grabbed once its keys are up.
        let (mut g, sts) = rig_n(2);
        sts[1].borrow_mut().held = true;
        g.open(0);
        assert_eq!(g.state, GrabState::Arming);
        sts[1].borrow_mut().held = false;
        g.remove(10, 1);
        assert_eq!(g.state, GrabState::Grabbed);
        assert!(sts[0].borrow().closed && sts[1].borrow().grabbed);
    }

    #[test]
    fn partial_grab_is_rolled_back() {
        let (mut g, sts) = rig_n(3);
        sts[1].borrow_mut().grab_err = Some(libc::EBUSY); // another program holds it
        g.open(0);
        assert_eq!(g.state, GrabState::Grabbed);
        assert_eq!(g.devs.iter().map(|d| d.fd()).collect::<Vec<_>>(), vec![10, 12], "the refusing device is dropped");
        assert!(sts[1].borrow().closed);
        // The first round's grabs were released before the retry.
        assert_eq!(sts[0].borrow().grab_calls, vec![true, false, true]);
        assert!(sts[0].borrow().grabbed && sts[2].borrow().grabbed);

        // Every device refuses: nothing grabbed, nothing left, idle.
        let (mut g, sts) = rig_n(2);
        for s in &sts {
            s.borrow_mut().grab_err = Some(libc::EBUSY);
        }
        g.open(0);
        assert_eq!(g.state, GrabState::Idle);
        assert!(g.devs.is_empty());
    }

    #[test]
    fn failed_ungrab_closes_the_device() {
        let (mut g, sts) = rig_n(2);
        g.open(0);
        assert_eq!(g.state, GrabState::Grabbed);
        sts[0].borrow_mut().ungrab_err = Some(libc::EIO);
        g.close(1);
        assert_eq!(g.state, GrabState::Idle);
        assert!(sts[0].borrow().closed, "closing the fd is what drops a grab the ioctl would not");
        assert!(!sts[0].borrow().grabbed && !sts[1].borrow().grabbed);
        assert!(g.devs.is_empty() && sts[1].borrow().closed, "idle: the other one is closed too");

        // The forced path too.
        let (mut g, sts) = rig_n(1);
        g.open(0);
        sts[0].borrow_mut().ungrab_err = Some(libc::EIO);
        sts[0].borrow_mut().held = true;
        g.force_release();
        assert_eq!(g.state, GrabState::Idle);
        assert!(sts[0].borrow().closed && !sts[0].borrow().grabbed);
    }

    #[test]
    fn press_racing_the_grab_lets_go_and_waits() {
        let (mut g, st) = rig();
        st.borrow_mut().press_on_grab = true;
        g.open(0);
        assert_eq!(g.state, GrabState::Arming, "a key went down as we grabbed: X must see its release");
        assert!(!st.borrow().grabbed);
        assert_eq!(st.borrow().grab_calls, vec![true, false]);
        st.borrow_mut().held = false;
        st.borrow_mut().queue = vec![ev(EV_KEY, KEY_A, 0)];
        g.on_readable(7, 1);
        assert_eq!(g.state, GrabState::Grabbed);
        assert!(st.borrow().grabbed);
    }

    #[test]
    fn rescan_only_while_idle() {
        let (mut g, _st) = rig();
        g.open(0);
        assert!(!g.replace_devs(Vec::new()), "never swap devices under a grab");
        g.force_release();
        let st2 = Rc::new(RefCell::new(FakeState::default()));
        assert!(g.replace_devs(vec![Fake(st2.clone(), 8)]));
        assert_eq!(g.take_removed(), vec![7]);
        g.open(1);
        assert!(st2.borrow().grabbed);
    }

    #[test]
    fn ioctl_numbers() {
        assert_eq!(EVIOCGRAB, 0x4004_4590);
        assert_eq!(eviocgkey(96), 0x8060_4518);
    }

    // ----- the input thread, with fakes only (no real input device is ever opened) ----------

    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::time::Instant;

    #[derive(Default)]
    struct SharedState {
        grabbed: bool,
        held: bool,
        queue: Vec<Event>,
        /// Fake devices currently open (their eventfd too).
        open: usize,
        /// `set_grab(true)` answers EAGAIN (another X client holds the keyboard).
        busy: bool,
    }

    /// A fake whose fd is a real eventfd, so the input thread can poll it.
    struct ThreadFake {
        st: Arc<Mutex<SharedState>>,
        fd: OwnedFd,
    }

    impl InputDev for ThreadFake {
        fn fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
        fn set_grab(&self, on: bool) -> io::Result<()> {
            let mut s = self.st.lock().unwrap();
            if on && s.busy {
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            s.grabbed = on;
            Ok(())
        }
        fn anything_held(&self) -> io::Result<bool> {
            Ok(self.st.lock().unwrap().held)
        }
        fn read_events(&self) -> io::Result<Vec<Event>> {
            sock::drain(self.fd.as_raw_fd());
            Ok(std::mem::take(&mut self.st.lock().unwrap().queue))
        }
    }

    impl Drop for ThreadFake {
        fn drop(&mut self) {
            let mut s = self.st.lock().unwrap();
            s.grabbed = false;
            s.open -= 1;
        }
    }

    /// Spawn an input owner over one fake device; `pokes` receives the fake's fd for input.
    fn thread_rig() -> (InputOwner, Arc<Mutex<SharedState>>, Receiver<RawFd>) {
        let st = Arc::new(Mutex::new(SharedState::default()));
        let (fd_tx, fd_rx) = mpsc::channel();
        let s = st.clone();
        let owner = InputOwner::spawn(move || {
            let d = ThreadFake { st: s.clone(), fd: sock::eventfd().unwrap() };
            s.lock().unwrap().open += 1;
            let _ = fd_tx.send(d.fd());
            vec![d]
        })
        .unwrap();
        (owner, st, fd_rx)
    }

    fn page(last_present_ns: u64) -> Arc<CtlMap> {
        let (_fd, ctl) = CtlMap::create().unwrap();
        ctl.stats.last_present_ns.store(last_present_ns, Ordering::Relaxed);
        Arc::new(ctl)
    }

    /// Notes until `n` arrived (or 2 s passed).
    fn notes_n(owner: &InputOwner, n: usize) -> Vec<InputNote> {
        let mut got = Vec::new();
        wait_until(Duration::from_secs(2), || {
            got.extend(owner.notes());
            got.len() >= n
        });
        got
    }

    fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
        let t0 = Instant::now();
        while t0.elapsed() < limit {
            if f() {
                return Some(t0.elapsed());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn watchdog_releases_while_the_daemon_is_stuck() {
        let (owner, st, _fds) = thread_rig();
        // The game presented just now, then hangs; the daemon's main loop never runs again
        // (this thread only watches the fake).
        let ctl = page(crate::server::monotonic_ns());
        assert_eq!(owner.open(ctl, 1), Some(1));
        assert!(st.lock().unwrap().grabbed);
        let t = wait_until(Duration::from_millis(3500), || !st.lock().unwrap().grabbed).expect("released by the watchdog");
        assert!(t >= Duration::from_millis(1500) && t <= Duration::from_millis(2900), "within one tick of WATCHDOG_NS: {t:?}");
        assert_eq!(notes_n(&owner, 1), vec![InputNote::Closed { gen: 1 }]);
    }

    #[test]
    fn esc_closes_on_the_input_thread_and_actions_flow() {
        let (owner, st, fds) = thread_rig();
        let ctl = page(crate::server::monotonic_ns());
        // A game that keeps presenting.
        let (c2, stop) = (ctl.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let s2 = stop.clone();
        let presenter = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                c2.stats.last_present_ns.store(crate::server::monotonic_ns(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        assert_eq!(owner.open(ctl, 7), Some(1));
        let fd = fds.recv().unwrap();
        st.lock().unwrap().queue = vec![ev(EV_KEY, KEY_RIGHT, 1), ev(EV_KEY, KEY_RIGHT, 0)];
        sock::ring(fd);
        assert_eq!(notes_n(&owner, 1), vec![InputNote::Action(Action::Next)]);
        {
            let mut s = st.lock().unwrap();
            s.queue = vec![ev(EV_KEY, KEY_ESC, 1)];
            s.held = true;
        }
        sock::ring(fd);
        assert_eq!(notes_n(&owner, 1), vec![InputNote::Closed { gen: 7 }]);
        assert!(st.lock().unwrap().grabbed, "Esc still down: the grab waits for its release");
        {
            let mut s = st.lock().unwrap();
            s.queue = vec![ev(EV_KEY, KEY_ESC, 0)];
            s.held = false;
        }
        sock::ring(fd);
        assert!(wait_until(Duration::from_secs(2), || !st.lock().unwrap().grabbed).is_some());
        assert!(wait_until(Duration::from_secs(1), || st.lock().unwrap().open == 0).is_some(), "Esc closed the bar: no device left open");
        stop.store(true, Ordering::Relaxed);
        presenter.join().unwrap();
    }

    #[test]
    fn a_keyboard_held_elsewhere_closes_the_bar_instead_of_leaving_it_deaf() {
        let (owner, st, _fds) = thread_rig();
        let ctl = page(crate::server::monotonic_ns());
        let (c2, stop) = (ctl.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let s2 = stop.clone();
        let presenter = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                c2.stats.last_present_ns.store(crate::server::monotonic_ns(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        st.lock().unwrap().busy = true;
        assert_eq!(owner.open(ctl.clone(), 5), Some(1));
        // Retried every ARM_TICK_NS meanwhile: freed within the window, the grab is taken.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!st.lock().unwrap().grabbed);
        st.lock().unwrap().busy = false;
        assert!(wait_until(Duration::from_millis(300), || st.lock().unwrap().grabbed).is_some(), "taken on a retry tick");
        owner.close();
        assert!(wait_until(Duration::from_secs(1), || st.lock().unwrap().open == 0).is_some());
        // Never freed: the bar is closed after ARM_GIVE_UP_NS, nothing left open.
        st.lock().unwrap().busy = true;
        let t0 = Instant::now();
        assert_eq!(owner.open(ctl, 6), Some(1));
        let got = {
            let mut got = Vec::new();
            wait_until(Duration::from_secs(5), || {
                got.extend(owner.notes());
                !got.is_empty()
            });
            got
        };
        assert_eq!(got, vec![InputNote::Closed { gen: 6 }]);
        assert!(t0.elapsed() >= Duration::from_millis(2500), "{:?}", t0.elapsed());
        assert_eq!(st.lock().unwrap().open, 0);
        stop.store(true, Ordering::Relaxed);
        presenter.join().unwrap();
    }

    /// The bar closing by any route leaves no device open on the input thread, so mouse
    /// movement wakes nobody; the next open scans again.
    #[test]
    fn no_device_stays_open_after_any_close() {
        let open = |st: &Arc<Mutex<SharedState>>| st.lock().unwrap().open;
        let (owner, st, _fds) = thread_rig();
        // Daemon close, keys up.
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 1), Some(1));
        assert_eq!(open(&st), 1);
        owner.close();
        assert!(wait_until(Duration::from_secs(1), || open(&st) == 0).is_some(), "close: 0 devices open");
        // Forced release (the game went away).
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 2), Some(1), "rescanned");
        owner.force_release();
        assert!(wait_until(Duration::from_secs(1), || open(&st) == 0).is_some(), "force release: 0 open");
        // Closed while still arming (the hotkey's keys still down).
        st.lock().unwrap().held = true;
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 3), Some(1));
        assert!(!st.lock().unwrap().grabbed);
        owner.close();
        assert!(wait_until(Duration::from_secs(1), || open(&st) == 0).is_some(), "close while arming: 0 open");
        st.lock().unwrap().held = false;
        // Quit while grabbed.
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 4), Some(1));
        drop(owner);
        assert_eq!(open(&st), 0, "quit: 0 open");
    }

    #[test]
    fn stuck_key_after_close_is_force_released_after_a_tick() {
        let (owner, st, _fds) = thread_rig();
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 1), Some(1));
        st.lock().unwrap().held = true;
        owner.close();
        let t = wait_until(Duration::from_secs(2), || !st.lock().unwrap().grabbed).expect("forced release");
        assert!(t >= Duration::from_millis(400), "a full tick to let the key come up: {t:?}");
        assert!(owner.notes().is_empty(), "closed by the daemon: no Closed note back");
    }

    #[test]
    fn force_release_and_drop_release_at_once() {
        let (owner, st, _fds) = thread_rig();
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 1), Some(1));
        st.lock().unwrap().held = true;
        owner.force_release();
        assert!(wait_until(Duration::from_millis(300), || !st.lock().unwrap().grabbed).is_some(), "peer gone: released at once");
        st.lock().unwrap().held = false;
        assert_eq!(owner.open(page(crate::server::monotonic_ns()), 2), Some(1), "devices rescanned on open");
        assert!(st.lock().unwrap().grabbed);
        drop(owner);
        assert!(!st.lock().unwrap().grabbed, "dropping the owner releases and joins");
    }
}
