//! Native `zbus` `org.kde.StatusNotifierItem` + `com.canonical.dbusmenu` system tray icon
//! for NFUA Sticky Notes, matching `nfua-sticky/nfua_sticky/ui/trayicon.py` and
//! `nfua-clipboard-rs/src/tray.rs`.
//!
//! Draws a crisp 16x16 and 32x32 monochrome folded-corner note outline glyph (with dog-ear
//! crease and 2 interior lines) in network byte order `[A, R, G, B]`, follows the shell
//! dark/light bar theme (`#ffffff` on dark bar, `#1a1a1a` on light bar), runs on a
//! background thread with a non-blocking wake pipe into the main `libc::poll()` loop, and
//! exposes `New Note`, `Notes List`, `Show All`, and `Quit` menu items via `com.canonical.dbusmenu`
//! (plus `ContextMenu` fallback).

use std::collections::HashMap;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nfua_common_rs::i18n;
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection as BusConn;
use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::MessageIterator;
use zbus::interface;
use zbus::message::Type as MessageType;
use zbus::MatchRule;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Str, Value as ZValue};

pub const MENU_ID_NEW: i32 = 1;
type SniToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);
type DbusMenuLayout = (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>));
pub const MENU_ID_LIST: i32 = 2;
pub const MENU_ID_SHOW_ALL: i32 = 3;
pub const MENU_ID_SEP: i32 = 4;
pub const MENU_ID_QUIT: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    NewNote,
    NotesList,
    ShowAll,
    Quit,
    ContextMenu(i32, i32),
}

fn dist_seg(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let l2 = dx * dx + dy * dy;
    if l2 <= 1e-6 {
        return ((px - x0).powi(2) + (py - y0).powi(2)).sqrt();
    }
    let t = (((px - x0) * dx + (py - y0) * dy) / l2).clamp(0.0, 1.0);
    let qx = x0 + t * dx;
    let qy = y0 + t * dy;
    ((px - qx).powi(2) + (py - qy).powi(2)).sqrt()
}

/// Render the Sticky Notes folded-corner monochrome outline glyph matching `trayicon.py`
/// in network byte order `[A, R, G, B]` for `org.kde.StatusNotifierItem.IconPixmap`.
pub fn render_sticky_icon_argb32_ink(size: i32, ink: (u8, u8, u8)) -> (i32, i32, Vec<u8>) {
    let s = size.max(16) as usize;
    let mut px = vec![0u8; s * s * 4];
    let sc = s as f32 / 16.0;
    let half_stroke = 0.75 * sc; // 1.5 logical px stroke weight matching trayicon.py

    // Exact segments in 16x16 logical space from trayicon.py:
    // Outer folded-corner note + dog-ear fold + 2 interior text lines
    let segs: [(f32, f32, f32, f32); 9] = [
        (2.25, 2.25, 13.75, 2.25),   // top edge
        (13.75, 2.25, 13.75, 9.75),  // right edge down to fold
        (13.75, 9.75, 9.75, 13.75),  // folded corner diagonal
        (9.75, 13.75, 2.25, 13.75),  // bottom edge
        (2.25, 13.75, 2.25, 2.25),   // left edge
        (9.75, 13.75, 9.75, 9.75),   // dog-ear vertical crease
        (9.75, 9.75, 13.75, 9.75),   // dog-ear horizontal crease
        (4.75, 5.75, 11.25, 5.75),   // line 1
        (4.75, 8.5, 8.0, 8.5),       // line 2
    ];

    for y in 0..s {
        for x in 0..s {
            // 4x4 supersampling for crisp anti-aliased diagonal + snapped H/V lines
            let mut hits = 0u32;
            for sy in 0..4 {
                let fy = y as f32 + (sy as f32 + 0.5) * 0.25;
                for sx in 0..4 {
                    let fx = x as f32 + (sx as f32 + 0.5) * 0.25;
                    let mut inside = false;
                    for &(ax, ay, bx, by) in &segs {
                        if dist_seg(fx, fy, ax * sc, ay * sc, bx * sc, by * sc) <= half_stroke {
                            inside = true;
                            break;
                        }
                    }
                    if inside {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                let a = ((hits * 255 + 8) / 16).min(255) as u8;
                let off = (y * s + x) * 4;
                px[off] = a; // A
                px[off + 1] = ink.0; // R
                px[off + 2] = ink.1; // G
                px[off + 3] = ink.2; // B
            }
        }
    }
    (s as i32, s as i32, px)
}

pub fn build_sticky_pixmaps(light_bar: bool) -> Vec<(i32, i32, Vec<u8>)> {
    let ink = if light_bar {
        (0x1a, 0x1a, 0x1a)
    } else {
        (0xff, 0xff, 0xff)
    };
    [16, 32]
        .into_iter()
        .map(|sz| render_sticky_icon_argb32_ink(sz, ink))
        .collect()
}

pub fn build_dbusmenu_root() -> (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>) {
    let make_item = |id: i32, props: Vec<(&str, OwnedValue)>| -> OwnedValue {
        let mut map: HashMap<String, OwnedValue> = HashMap::new();
        for (k, v) in props {
            map.insert(k.to_string(), v);
        }
        let children: Vec<OwnedValue> = Vec::new();
        OwnedValue::try_from(ZValue::from((id, map, children))).expect("dbusmenu node")
    };

    let children = vec![
        make_item(
            MENU_ID_NEW,
            vec![
                ("label", OwnedValue::from(Str::from(i18n::tr("New Note")))),
                ("enabled", OwnedValue::from(true)),
                ("visible", OwnedValue::from(true)),
            ],
        ),
        make_item(
            MENU_ID_LIST,
            vec![
                ("label", OwnedValue::from(Str::from(i18n::tr("Notes List")))),
                ("enabled", OwnedValue::from(true)),
                ("visible", OwnedValue::from(true)),
            ],
        ),
        make_item(
            MENU_ID_SHOW_ALL,
            vec![
                ("label", OwnedValue::from(Str::from(i18n::tr("Show All")))),
                ("enabled", OwnedValue::from(true)),
                ("visible", OwnedValue::from(true)),
            ],
        ),
        make_item(
            MENU_ID_SEP,
            vec![
                ("type", OwnedValue::from(Str::from("separator"))),
                ("visible", OwnedValue::from(true)),
            ],
        ),
        make_item(
            MENU_ID_QUIT,
            vec![
                ("label", OwnedValue::from(Str::from(i18n::tr("Quit")))),
                ("enabled", OwnedValue::from(true)),
                ("visible", OwnedValue::from(true)),
            ],
        ),
    ];

    let mut root_props: HashMap<String, OwnedValue> = HashMap::new();
    root_props.insert(
        "children-display".into(),
        OwnedValue::from(Str::from("submenu")),
    );
    (0, root_props, children)
}

fn wake_pipe(fd: RawFd) {
    let b = 1u8;
    unsafe {
        let _ = libc::write(fd, (&b as *const u8).cast::<libc::c_void>(), 1);
    }
}

struct StickySniObject {
    dark_pixmaps: Vec<(i32, i32, Vec<u8>)>,
    light_pixmaps: Vec<(i32, i32, Vec<u8>)>,
    tx: mpsc::Sender<TrayAction>,
    wake_tx: RawFd,
}

impl StickySniObject {
    fn emit(&self, act: TrayAction) {
        let _ = self.tx.send(act);
        wake_pipe(self.wake_tx);
    }
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StickySniObject {
    #[zbus(property)]
    fn category(&self) -> String {
        "ApplicationStatus".into()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        "nfua-sticky".into()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        i18n::tr("Sticky Notes").to_owned()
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
        ObjectPath::from_static_str_unchecked("/MenuBar").into()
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
        let light = nfua_common_rs::theme::current_theme().shell_mode
            == nfua_common_rs::theme::ThemeMode::Light;
        if light {
            self.light_pixmaps.clone()
        } else {
            self.dark_pixmaps.clone()
        }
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
    fn tool_tip(&self) -> SniToolTip {
        (String::new(), Vec::new(), i18n::tr("Sticky Notes").to_owned(), String::new())
    }

    fn activate(&self, _x: i32, _y: i32) {
        self.emit(TrayAction::ShowAll);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        self.emit(TrayAction::NewNote);
    }

    fn context_menu(&self, x: i32, y: i32) {
        self.emit(TrayAction::ContextMenu(x, y));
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

struct StickyDbusMenu {
    tx: mpsc::Sender<TrayAction>,
    wake_tx: RawFd,
}

impl StickyDbusMenu {
    fn emit(&self, act: TrayAction) {
        let _ = self.tx.send(act);
        wake_pipe(self.wake_tx);
    }
}

#[interface(name = "com.canonical.dbusmenu")]
impl StickyDbusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "normal".into()
    }

    fn get_layout(
        &self,
        _parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> DbusMenuLayout {
        (1, build_dbusmenu_root())
    }

    fn about_to_show(&self, _id: i32) -> bool {
        true
    }

    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        match id {
            MENU_ID_NEW => self.emit(TrayAction::NewNote),
            MENU_ID_LIST => self.emit(TrayAction::NotesList),
            MENU_ID_SHOW_ALL => self.emit(TrayAction::ShowAll),
            MENU_ID_QUIT => self.emit(TrayAction::Quit),
            _ => {}
        }
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

fn query_watcher_owner(conn: &BusConn) -> Option<String> {
    let rep = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(WATCHER_NAME,),
        )
        .ok()?;
    let owner: String = rep.body().deserialize().ok()?;
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";

fn lock_ignoring_poison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

fn stop_flag(stop: &(Mutex<bool>, Condvar)) -> bool {
    *lock_ignoring_poison(&stop.0)
}

/// Match rule for `NameOwnerChanged` of the `StatusNotifierWatcher` name only.
fn watcher_owner_rule() -> Option<MatchRule<'static>> {
    Some(
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.DBus")
            .ok()?
            .interface("org.freedesktop.DBus")
            .ok()?
            .member("NameOwnerChanged")
            .ok()?
            .add_arg(WATCHER_NAME)
            .ok()?
            .build(),
    )
}

/// Ask the bus to route watcher owner changes to us and open an iterator over every incoming
/// message (it also sees `Drop`'s wake-up ping). `None` when the bus refuses the rule.
fn watcher_owner_signals(conn: &BusConn) -> Option<(MatchRule<'static>, MessageIterator)> {
    let rule = watcher_owner_rule()?;
    let iter = MessageIterator::from(conn);
    DBusProxy::new(conn).ok()?.add_match_rule(rule.clone()).ok()?;
    Some((rule, iter))
}

/// (Re-)register with the current watcher when its owner differs from the last registration.
fn sync_registration(
    conn: &BusConn,
    service_name: &str,
    registered_owner: &mut Option<String>,
    shown: &AtomicBool,
) {
    match query_watcher_owner(conn) {
        Some(owner) => {
            if registered_owner.as_deref() != Some(owner.as_str()) {
                if register_with_watcher(conn, service_name) {
                    *registered_owner = Some(owner);
                    shown.store(true, Ordering::SeqCst);
                } else {
                    *registered_owner = None;
                }
            }
        }
        None => *registered_owner = None,
    }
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

pub struct StickyTray {
    rx: mpsc::Receiver<TrayAction>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    /// The worker's bus connection while it waits for signals (used by `Drop` to wake it).
    conn_slot: Arc<Mutex<Option<BusConn>>>,
    shown: Arc<AtomicBool>,
    wake_rx: RawFd,
    wake_tx: RawFd,
    worker: Option<JoinHandle<()>>,
}

impl StickyTray {
    pub fn start() -> Option<Self> {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        let wake_rx = fds[0];
        let wake_tx = fds[1];

        let service_name = format!("org.kde.StatusNotifierItem-{}-sticky", std::process::id());
        let dark_pixmaps = build_sticky_pixmaps(false);
        let light_pixmaps = build_sticky_pixmaps(true);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_t = Arc::clone(&stop);
        let conn_slot: Arc<Mutex<Option<BusConn>>> = Arc::new(Mutex::new(None));
        let conn_slot_t = Arc::clone(&conn_slot);
        let shown = Arc::new(AtomicBool::new(false));
        let shown_t = Arc::clone(&shown);

        let worker = match thread::Builder::new()
            .name("nfua-sticky-tray".into())
            .spawn(move || {
                let sni = StickySniObject {
                    dark_pixmaps,
                    light_pixmaps,
                    tx: tx.clone(),
                    wake_tx,
                };
                let menu = StickyDbusMenu { tx, wake_tx };
                let Ok(builder) = BusBuilder::session() else {
                    return;
                };
                let Ok(builder) = builder.name(service_name.as_str()) else {
                    return;
                };
                let builder = builder.allow_name_replacements(false).replace_existing_names(false);
                let Ok(builder) = builder.serve_at("/StatusNotifierItem", sni) else {
                    return;
                };
                let Ok(builder) = builder.serve_at("/MenuBar", menu) else {
                    return;
                };
                let Ok(conn) = builder.build() else {
                    return;
                };
                // Bus name & SNI object are live on the session bus
                shown_t.store(true, Ordering::SeqCst);

                let mut registered_owner: Option<String> = None;
                if let Some((rule, iter)) = watcher_owner_signals(&conn) {
                    // Event-driven (zero idle wakeups): register now, then again only when the
                    // `StatusNotifierWatcher` changes owner (taskbar restart). `Drop` wakes the
                    // iterator with a `Peer.Ping` to ourselves once it set the stop flag.
                    *lock_ignoring_poison(&conn_slot_t) = Some(conn.clone());
                    if !stop_flag(&stop_t) {
                        sync_registration(&conn, &service_name, &mut registered_owner, &shown_t);
                        for msg in iter {
                            if stop_flag(&stop_t) {
                                break;
                            }
                            let Ok(msg) = msg else {
                                continue;
                            };
                            if rule.matches(&msg).unwrap_or(false) {
                                sync_registration(&conn, &service_name, &mut registered_owner, &shown_t);
                            }
                        }
                    }
                    lock_ignoring_poison(&conn_slot_t).take();
                } else {
                    // Fallback when the bus refuses the match rule: re-check once a second.
                    loop {
                        sync_registration(&conn, &service_name, &mut registered_owner, &shown_t);
                        let (lock, cv) = &*stop_t;
                        let guard = lock_ignoring_poison(lock);
                        if *guard {
                            break;
                        }
                        let (guard, _) = match cv.wait_timeout(guard, Duration::from_secs(1)) {
                            Ok(res) => res,
                            Err(e) => e.into_inner(),
                        };
                        if *guard {
                            break;
                        }
                    }
                }
                shown_t.store(false, Ordering::SeqCst);
            }) {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    libc::close(wake_rx);
                    libc::close(wake_tx);
                }
                return None;
            }
        };

        Some(Self {
            rx,
            stop,
            conn_slot,
            shown,
            wake_rx,
            wake_tx,
            worker: Some(worker),
        })
    }

    pub fn is_shown(&self) -> bool {
        self.shown.load(Ordering::SeqCst)
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_rx
    }

    pub fn drain_actions(&self) -> Vec<TrayAction> {
        let mut buf = [0u8; 64];
        unsafe {
            while libc::read(self.wake_rx, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) > 0
            {
            }
        }
        let mut out = Vec::new();
        while let Ok(act) = self.rx.try_recv() {
            out.push(act);
        }
        out
    }
}

impl Drop for StickyTray {
    fn drop(&mut self) {
        self.shown.store(false, Ordering::SeqCst);
        {
            let (lock, cv) = &*self.stop;
            let mut stopped = match lock.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            *stopped = true;
            cv.notify_all();
        }
        // Wake a worker blocked on the signal iterator: any incoming message does, so ping
        // ourselves. Without a stored connection the worker is still starting (it checks the
        // stop flag right after storing one) or uses the condvar fallback.
        let conn = lock_ignoring_poison(&self.conn_slot).take();
        if let Some(conn) = conn {
            if let Some(me) = conn.unique_name().map(|n| n.to_string()) {
                let _ = conn.call_method(
                    Some(me.as_str()),
                    "/StatusNotifierItem",
                    Some("org.freedesktop.DBus.Peer"),
                    "Ping",
                    &(),
                );
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        unsafe {
            libc::close(self.wake_rx);
            libc::close(self.wake_tx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sticky_tray_pixmaps_and_dbusmenu_layout() {
        let dark = build_sticky_pixmaps(false);
        assert_eq!(dark.len(), 2);
        assert_eq!((dark[0].0, dark[0].1), (16, 16));
        assert_eq!(dark[0].2.len(), 16 * 16 * 4);
        assert_eq!((dark[1].0, dark[1].1), (32, 32));
        assert_eq!(dark[1].2.len(), 32 * 32 * 4);

        // Top-left corner (0, 0) is transparent
        assert_eq!(&dark[0].2[0..4], &[0, 0, 0, 0]);
        // Top border around (8, 2) on 16x16 is white opaque
        let off = (2 * 16 + 8) * 4;
        assert!(dark[0].2[off] > 200);
        assert_eq!(&dark[0].2[off + 1..off + 4], &[0xff, 0xff, 0xff]);

        // Light bar ink is #1a1a1a
        let light = build_sticky_pixmaps(true);
        assert_eq!(&light[0].2[off + 1..off + 4], &[0x1a, 0x1a, 0x1a]);

        // Verify dbusmenu contains all 5 items (New Note, Notes List, Show All, separator, Quit)
        let (root_id, root_props, children) = build_dbusmenu_root();
        assert_eq!(root_id, 0);
        assert!(root_props.contains_key("children-display"));
        assert_eq!(children.len(), 5);
    }

    #[test]
    fn w2_watcher_rule_matches_only_watcher_owner_changes() {
        use zbus::message::Message;
        let rule = watcher_owner_rule().expect("rule");
        let noc = |name: &str| {
            Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged")
                .expect("builder")
                .sender("org.freedesktop.DBus")
                .expect("sender")
                .build(&(name, "", ":1.42"))
                .expect("msg")
        };
        assert!(rule.matches(&noc(WATCHER_NAME)).unwrap_or(false));
        assert!(!rule.matches(&noc("org.example.Other")).unwrap_or(true));
        let ping = Message::method_call("/StatusNotifierItem", "Ping")
            .expect("builder")
            .interface("org.freedesktop.DBus.Peer")
            .expect("iface")
            .build(&())
            .expect("msg");
        assert!(!rule.matches(&ping).unwrap_or(true), "the stop ping only wakes the loop");
    }
}
