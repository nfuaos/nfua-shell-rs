//! Native `zbus` `org.kde.StatusNotifierItem` system tray icon with live CPU history bar meter
//! matching C++/Qt6 `nfua-taskmgr/src/mainwindow.cpp:trayMeter` & `updateTray`.
//!
//! Runs on a lightweight background thread so D-Bus NEVER blocks the main X11 UI thread.
//! Clicking the icon writes a wake byte to a non-blocking pipe polled by `libc::poll`.

use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use zbus::blocking::Connection as BusConn;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;

static TRAY_SEQ: AtomicU32 = AtomicU32::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Activate,
    ContextMenu(i32, i32),
}

/// Render the exact C++ `trayMeter(s, cpu)` CPU history bar graph as ARGB32 big-endian
/// (`[A, R, G, B]` network byte order required by `org.kde.StatusNotifierItem.IconPixmap`).
pub fn render_tray_meter_argb32(size: i32, samples: &[f32]) -> (i32, i32, Vec<u8>) {
    let s = size.max(8) as usize;
    let mut px = vec![0u8; s * s * 4];

    let set_rect = |buf: &mut [u8], x0: usize, y0: usize, w: usize, h: usize, rgb: (u8, u8, u8)| {
        let x1 = (x0 + w).min(s);
        let y1 = (y0 + h).min(s);
        for y in y0..y1 {
            for x in x0..x1 {
                let off = (y * s + x) * 4;
                if off + 3 < buf.len() {
                    buf[off] = 0xff; // A
                    buf[off + 1] = rgb.0; // R
                    buf[off + 2] = rgb.1; // G
                    buf[off + 3] = rgb.2; // B
                }
            }
        }
    };

    // Outer 1px muted-green frame (#9aa89a), dark interior (#101810)
    set_rect(&mut px, 0, 0, s, s, (0x9a, 0xa8, 0x9a));
    if s > 2 {
        set_rect(&mut px, 1, 1, s - 2, s - 2, (0x10, 0x18, 0x10));
    }

    let inner = s.saturating_sub(4);
    if inner > 0 {
        let bw = (s / 16).max(2);
        let bars = (inner / bw).max(1);
        let n = samples.len();
        for i in 0..bars {
            let v = if n + i >= bars {
                let idx = n + i - bars;
                samples.get(idx).copied().unwrap_or(0.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let h = (((v / 100.0) * inner as f32 + 0.5) as usize).clamp(1, inner);
            let x0 = 2 + (i * inner) / bars;
            let x1 = 2 + ((i + 1) * inner) / bars;
            let col = if v > 85.0 {
                (0xe0, 0x50, 0x30) // warm red above 85%
            } else {
                (0x5f, 0xd6, 0x4a) // crisp green meter bar
            };
            if x1 > x0 {
                set_rect(&mut px, x0, s - 2 - h, x1 - x0, h, col);
            }
        }
    }

    (s as i32, s as i32, px)
}

pub fn build_tray_pixmaps(samples: &[f32]) -> Vec<(i32, i32, Vec<u8>)> {
    [16, 24, 32, 48]
        .into_iter()
        .map(|sz| render_tray_meter_argb32(sz, samples))
        .collect()
}

struct TrayShared {
    pixmaps: Vec<(i32, i32, Vec<u8>)>,
    tooltip: String,
    dirty_icon: bool,
    dirty_tip: bool,
}

type TrayPixmapEntry = (i32, i32, Vec<u8>);
type TrayToolTip = (String, Vec<TrayPixmapEntry>, String, String);

struct SniObject {
    shared: Arc<Mutex<TrayShared>>,
    tx: mpsc::Sender<TrayEvent>,
    wake_tx: RawFd,
}

impl SniObject {
    fn notify_main(&self, ev: TrayEvent) {
        let _ = self.tx.send(ev);
        let b = 1u8;
        unsafe {
            let _ = libc::write(self.wake_tx, (&b as *const u8).cast::<libc::c_void>(), 1);
        }
    }
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl SniObject {
    #[zbus(property)]
    fn category(&self) -> String {
        "SystemServices".into()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        "nfua-taskmgr".into()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        i18n::tr("Task Manager").into()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "Active".into()
    }

    #[zbus(property)]
    fn window_id(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        zbus::zvariant::ObjectPath::from_static_str_unchecked("/NO_DBUSMENU").into()
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        self.shared
            .lock()
            .map(|g| g.pixmaps.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn tool_tip(&self) -> TrayToolTip {
        let tip = self
            .shared
            .lock()
            .map(|g| g.tooltip.clone())
            .unwrap_or_else(|_| i18n::tr("Task Manager").into());
        (String::new(), Vec::new(), tip, String::new())
    }

    fn activate(&self, _x: i32, _y: i32) {
        self.notify_main(TrayEvent::Activate);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        self.notify_main(TrayEvent::Activate);
    }

    fn context_menu(&self, x: i32, y: i32) {
        self.notify_main(TrayEvent::ContextMenu(x, y));
    }

    fn scroll(&self, _delta: i32, _orientation: String) {}

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

fn register_with_watcher(conn: &BusConn, service_name: &str) -> bool {
    conn.call_method(
        Some("org.kde.StatusNotifierWatcher"),
        "/StatusNotifierWatcher",
        Some("org.kde.StatusNotifierWatcher"),
        "RegisterStatusNotifierItem",
        &(service_name,),
    )
    .is_ok()
}

pub struct TrayHandle {
    shared: Arc<Mutex<TrayShared>>,
    rx: mpsc::Receiver<TrayEvent>,
    stop: Arc<AtomicBool>,
    wake_rx: RawFd,
    wake_tx: RawFd,
    worker: Option<JoinHandle<()>>,
    /// Wakes the worker when the icon / tooltip changed or on shutdown (it
    /// sleeps on this instead of polling every 120 ms).
    notify: mpsc::Sender<()>,
    last_cpu_drawn: f32,
    last_draw_at: Instant,
    last_tip: String,
    service_name: String,
}

/// How often the worker re-checks the StatusNotifierWatcher owner: quickly while
/// not registered (the taskbar may still be starting), slowly once registered
/// (only a taskbar restart changes the owner).
fn watcher_recheck_interval(registered: bool) -> Duration {
    if registered {
        Duration::from_secs(5)
    } else {
        Duration::from_secs(2)
    }
}

/// Subscribe to `NameOwnerChanged` for the StatusNotifierWatcher name only and raise
/// `flag` + poke the worker on every change. Returns the task (cancelled on drop), or `None`
/// if the subscription failed (the worker then falls back to periodic polling).
fn spawn_watcher_owner_watch(
    conn: &zbus::blocking::Connection,
    flag: &Arc<AtomicBool>,
    notify: mpsc::Sender<()>,
) -> Option<zbus::Task<()>> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .ok()?
        .interface("org.freedesktop.DBus")
        .ok()?
        .member("NameOwnerChanged")
        .ok()?
        .arg(0, "org.kde.StatusNotifierWatcher")
        .ok()?
        .build();
    let inner = conn.inner();
    let mut stream = zbus::block_on(zbus::MessageStream::for_match_rule(rule, inner, Some(4))).ok()?;
    let flag = Arc::clone(flag);
    Some(inner.executor().spawn(
        async move {
            use futures_lite::StreamExt;
            while let Some(Ok(_)) = stream.next().await {
                flag.store(true, Ordering::SeqCst);
                if notify.send(()).is_err() {
                    break;
                }
            }
        },
        "sni-watcher-owner",
    ))
}

impl TrayHandle {
    pub fn start(initial_samples: &[f32], initial_tip: String) -> Option<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return None;
        }
        let wake_rx = fds[0];
        let wake_tx = fds[1];

        let seq = TRAY_SEQ.fetch_add(1, Ordering::Relaxed);
        let service_name = format!("org.kde.StatusNotifierItem-{}-{seq}", std::process::id());
        let shared = Arc::new(Mutex::new(TrayShared {
            pixmaps: build_tray_pixmaps(initial_samples),
            tooltip: initial_tip.clone(),
            dirty_icon: false,
            dirty_tip: false,
        }));
        let (tx, rx) = mpsc::channel();
        let (notify, notify_rx) = mpsc::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));

        let shared_t = Arc::clone(&shared);
        let stop_t = Arc::clone(&stop);
        let notify_sig = notify.clone();
        let svc_t = service_name.clone();

        let worker = thread::Builder::new()
            .name("nfua-taskmgr-tray".into())
            .spawn(move || {
                let obj = SniObject {
                    shared: Arc::clone(&shared_t),
                    tx,
                    wake_tx,
                };
                let Ok(builder) = crate::bus::session_builder() else { return };
                let Ok(builder) = builder.name(svc_t.as_str()) else { return };
                let builder = builder.allow_name_replacements(false).replace_existing_names(false);
                let Ok(builder) = builder.serve_at("/StatusNotifierItem", obj) else { return };
                let Ok(conn) = builder.build() else { return };

                let query_watcher_owner = |c: &zbus::blocking::Connection| -> Option<String> {
                    c.call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "GetNameOwner",
                        &("org.kde.StatusNotifierWatcher",),
                    )
                    .ok()
                    .and_then(|m| m.body().deserialize::<String>().ok())
                };

                // Narrow NameOwnerChanged(arg0 = watcher) subscription: a taskbar (re)start wakes
                // this worker instead of a GetNameOwner poll every few seconds. The task runs on
                // the connection's own executor thread and is cancelled when dropped below.
                let owner_changed = Arc::new(AtomicBool::new(false));
                let owner_watch = spawn_watcher_owner_watch(&conn, &owner_changed, notify_sig);

                let mut registered = register_with_watcher(&conn, &svc_t);
                let mut watcher_owner = if registered || owner_watch.is_some() {
                    query_watcher_owner(&conn)
                } else {
                    None
                };
                let mut last_reg_try = Instant::now();

                while !stop_t.load(Ordering::Relaxed) {
                    let signalled = owner_changed.swap(false, Ordering::SeqCst);
                    let poll_due = owner_watch.is_none()
                        || (!registered && watcher_owner.is_some());
                    if signalled
                        || (poll_due && last_reg_try.elapsed() >= watcher_recheck_interval(registered))
                    {
                        last_reg_try = Instant::now();
                        let cur_owner = query_watcher_owner(&conn);
                        if cur_owner.is_some()
                            && (!registered || cur_owner != watcher_owner || signalled)
                        {
                            registered = register_with_watcher(&conn, &svc_t);
                        } else if cur_owner.is_none() {
                            registered = false;
                        }
                        watcher_owner = cur_owner;
                    }

                    let (emit_icon, emit_tip) = if let Ok(mut g) = shared_t.lock() {
                        let di = g.dirty_icon;
                        let dt = g.dirty_tip;
                        g.dirty_icon = false;
                        g.dirty_tip = false;
                        (di, dt)
                    } else {
                        (false, false)
                    };

                    if registered && (emit_icon || emit_tip) {
                        if let Ok(iface_ref) =
                            conn.object_server().interface::<_, SniObject>("/StatusNotifierItem")
                        {
                            let emitter = iface_ref.signal_emitter();
                            if emit_icon {
                                let _ = zbus::block_on(SniObject::new_icon(emitter));
                            }
                            if emit_tip {
                                let _ = zbus::block_on(SniObject::new_tool_tip(emitter));
                            }
                        }
                    }

                    // Sleep until the next change / shutdown / watcher owner change. Only poll the
                    // watcher when the subscription failed or a present watcher refused us.
                    let poll_due = owner_watch.is_none() || (!registered && watcher_owner.is_some());
                    let res = if poll_due {
                        let wait = watcher_recheck_interval(registered)
                            .saturating_sub(last_reg_try.elapsed());
                        notify_rx.recv_timeout(wait.max(Duration::from_millis(10)))
                    } else {
                        notify_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    };
                    match res {
                        Ok(()) => while notify_rx.try_recv().is_ok() {},
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                drop(owner_watch);
                // Dropping `conn` automatically unregisters our D-Bus bus name!
            })
            .ok();
        let Some(worker) = worker else {
            unsafe {
                libc::close(wake_rx);
                libc::close(wake_tx);
            }
            return None;
        };

        Some(Self {
            shared,
            rx,
            stop,
            wake_rx,
            wake_tx,
            worker: Some(worker),
            notify,
            last_cpu_drawn: -100.0,
            last_draw_at: Instant::now() - Duration::from_secs(10),
            last_tip: initial_tip,
            service_name,
        })
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_rx
    }

    #[allow(dead_code)]
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    pub fn poll_events(&self) -> Vec<TrayEvent> {
        let mut buf = [0u8; 64];
        unsafe {
            while libc::read(self.wake_rx, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) > 0 {}
        }
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn update(&mut self, cpu_pct: f32, samples: &[f32], tip: &str) {
        let tip_changed = tip != self.last_tip;
        let icon_due = (cpu_pct - self.last_cpu_drawn).abs() >= 2.0
            || self.last_draw_at.elapsed() >= Duration::from_secs(5);
        if !tip_changed && !icon_due {
            return;
        }
        let mut changed = false;
        if let Ok(mut g) = self.shared.lock() {
            if tip_changed {
                g.tooltip = tip.to_string();
                g.dirty_tip = true;
                changed = true;
                self.last_tip = tip.to_string();
            }
            if icon_due {
                let next_px = build_tray_pixmaps(samples);
                if next_px != g.pixmaps {
                    g.pixmaps = next_px;
                    g.dirty_icon = true;
                    changed = true;
                }
                self.last_cpu_drawn = cpu_pct;
                self.last_draw_at = Instant::now();
            }
        }
        if changed {
            let _ = self.notify.send(());
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.notify.send(());
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        unsafe {
            libc::close(self.wake_rx);
            libc::close(self.wake_tx);
        }
    }
}
