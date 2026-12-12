//! Native `zbus` `org.kde.StatusNotifierItem` system tray icon for Clipboard History.
//!
//! Draws a crisp monochrome clipboard outline glyph (board + top clip + 3 horizontal lines
//! on a transparent background) at 16x16 and 32x32 in network-order `[A, R, G, B]` using a
//! contrast-safe ink colour resolved from `shell/theme.json` and `taskbar/config.json`, runs on a
//! lightweight background thread so D-Bus never blocks the X11 UI thread, wakes `libc::poll` via a
//! non-blocking pipe on click, emits `org.kde.StatusNotifierItem.NewIcon` when the taskbar theme
//! flips polarity, and re-registers as soon as `org.kde.StatusNotifierWatcher` changes owner
//! (e.g. after a taskbar restart), driven by a `NameOwnerChanged` subscription instead of polling.

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, ThemeMode};
use serde_json::Value;
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection as BusConn;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;

type SniToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

#[derive(Debug)]
pub enum TrayAction {
    Toggle(i32, i32),
    DbusSetText(String, Option<mpsc::SyncSender<()>>),
    DbusShow,
    DbusHide,
    DbusToggle,
    DbusShowEmoji,
    DbusClear,
    DbusClearClipboard,
    DbusPin(usize, bool, mpsc::SyncSender<bool>),
}

#[derive(Debug, Clone, Default)]
pub struct ClipboardBusSnapshot {
    pub current_text: String,
    pub previews: Vec<String>,
    pub full_texts: Vec<String>,
}

fn round_px(v: f32) -> usize {
    (v + 0.5).floor().max(0.0) as usize
}

/// Render a crisp monochrome clipboard outline glyph (board + top clip + 3 horizontal lines
/// inside, transparent background) in network byte order `[A, R, G, B]` for
/// `org.kde.StatusNotifierItem.IconPixmap`.
#[allow(dead_code)]
pub fn render_clipboard_icon_argb32(size: i32) -> (i32, i32, Vec<u8>) {
    render_clipboard_icon_argb32_ink(size, (0xff, 0xff, 0xff))
}

pub fn render_clipboard_icon_argb32_ink(size: i32, ink: (u8, u8, u8)) -> (i32, i32, Vec<u8>) {
    let s = size.max(16) as usize;
    let mut px = vec![0u8; s * s * 4];
    let sc = s as f32 / 16.0;
    let t = round_px(sc).max(1);

    let blend_px = |buf: &mut [u8], x: usize, y: usize, alpha: u8| {
        if x >= s || y >= s || alpha == 0 {
            return;
        }
        let off = (y * s + x) * 4;
        if off + 3 < buf.len() {
            let next = buf[off].max(alpha);
            buf[off] = next; // A
            buf[off + 1] = ink.0; // R
            buf[off + 2] = ink.1; // G
            buf[off + 3] = ink.2; // B
        }
    };

    let fill_rect = |buf: &mut [u8], x0: usize, y0: usize, w: usize, h: usize| {
        let x1 = (x0 + w).min(s);
        let y1 = (y0 + h).min(s);
        for y in y0..y1 {
            for x in x0..x1 {
                blend_px(buf, x, y, 0xff);
            }
        }
    };

    // 14 px optical height centered in 16 px logical box; equal L/R margins for body and clip
    let h = round_px(14.0 * sc);
    let top = s.saturating_sub(h) / 2;
    let bot = top + h;

    let mut bw = round_px(10.0 * sc);
    if !s.saturating_sub(bw).is_multiple_of(2) {
        if (bw as f32) <= 10.0 * sc {
            bw += 1;
        } else {
            bw = bw.saturating_sub(1);
        }
    }
    let bx = s.saturating_sub(bw) / 2;

    let mut cw = round_px(4.0 * sc).max(3 * t);
    if !s.saturating_sub(cw).is_multiple_of(2) {
        if (cw as f32) <= 4.0 * sc {
            cw += 1;
        } else {
            cw = cw.saturating_sub(1);
        }
    }
    let cx = s.saturating_sub(cw) / 2;
    let ch = round_px(3.0 * sc).max(3 * t);
    let cy = top;

    let by = cy + t;
    let bh = bot.saturating_sub(by);
    let gap = t;
    let gx0 = cx.saturating_sub(gap);
    let gx1 = cx + cw + gap;
    let max_r = gx0.saturating_sub(bx);
    let r_corner = round_px(1.2 * sc)
        .max(t)
        .min(max_r.saturating_sub((t / 2).max(1)));

    // 1. Top clip (hollow outline rectangle)
    fill_rect(&mut px, cx, cy, cw, t);
    fill_rect(&mut px, cx, cy + ch.saturating_sub(t), cw, t);
    fill_rect(&mut px, cx, cy, t, ch);
    fill_rect(&mut px, cx + cw.saturating_sub(t), cy, t, ch);

    // 2. Integer-snapped board walls (left, right, bottom, top-left, top-right)
    if bh > 2 * r_corner {
        fill_rect(&mut px, bx, by + r_corner, t, bh - 2 * r_corner);
        fill_rect(
            &mut px,
            bx + bw.saturating_sub(t),
            by + r_corner,
            t,
            bh - 2 * r_corner,
        );
    }
    if bw > 2 * r_corner {
        fill_rect(
            &mut px,
            bx + r_corner,
            by + bh.saturating_sub(t),
            bw - 2 * r_corner,
            t,
        );
    }
    if gx0 > bx + r_corner {
        fill_rect(&mut px, bx + r_corner, by, gx0 - (bx + r_corner), t);
    }
    let top_r_end = (bx + bw).saturating_sub(r_corner);
    if top_r_end > gx1 {
        fill_rect(&mut px, gx1, by, top_r_end - gx1, t);
    }

    // 3. Three crisp horizontal lines inside the clipboard board
    let lx0 = bx + 2 * t;
    let lx1_full = (bx + bw).saturating_sub(2 * t);
    if lx1_full > lx0 {
        let full_w = lx1_full - lx0;
        let short_w = round_px(full_w as f32 * 0.67).max(2 * t).min(full_w);
        let ly1 = round_px(6.0 * sc);
        let ly2 = round_px(9.0 * sc);
        let ly3 = round_px(12.0 * sc);
        fill_rect(&mut px, lx0, ly1, full_w, t);
        fill_rect(&mut px, lx0, ly2, full_w, t);
        fill_rect(&mut px, lx0, ly3, short_w, t);
    }

    // 4. Anti-aliased curved outer body corners inside each r_corner x r_corner box
    if r_corner > 0 {
        let r_out = r_corner as f32;
        let r_in = (r_corner as f32 - t as f32).max(0.0);
        let corners: [(usize, usize, f32, f32); 4] = [
            (bx, by, (bx + r_corner) as f32, (by + r_corner) as f32),
            (
                bx + bw - r_corner,
                by,
                (bx + bw - r_corner) as f32,
                (by + r_corner) as f32,
            ),
            (
                bx + bw - r_corner,
                by + bh - r_corner,
                (bx + bw - r_corner) as f32,
                (by + bh - r_corner) as f32,
            ),
            (
                bx,
                by + bh - r_corner,
                (bx + r_corner) as f32,
                (by + bh - r_corner) as f32,
            ),
        ];
        for (cx0, cy0, ax, ay) in corners {
            for dy in 0..r_corner {
                for dx in 0..r_corner {
                    let px_x = cx0 + dx;
                    let px_y = cy0 + dy;
                    let mut hits = 0u32;
                    for sy in 0..4 {
                        for sx in 0..4 {
                            let fx = px_x as f32 + (sx as f32 + 0.5) * 0.25 - ax;
                            let fy = px_y as f32 + (sy as f32 + 0.5) * 0.25 - ay;
                            let d = (fx * fx + fy * fy).sqrt();
                            if d >= r_in && d <= r_out {
                                hits += 1;
                            }
                        }
                    }
                    if hits > 0 {
                        let a = ((hits * 255 + 8) / 16).min(255) as u8;
                        blend_px(&mut px, px_x, px_y, a);
                    }
                }
            }
        }
    }

    (s as i32, s as i32, px)
}

#[allow(dead_code)]
pub fn build_clipboard_pixmaps() -> Vec<(i32, i32, Vec<u8>)> {
    build_clipboard_pixmaps_ink((0xff, 0xff, 0xff))
}

pub fn build_clipboard_pixmaps_ink(ink: (u8, u8, u8)) -> Vec<(i32, i32, Vec<u8>)> {
    [16, 32]
        .into_iter()
        .map(|sz| render_clipboard_icon_argb32_ink(sz, ink))
        .collect()
}

/// Path to `~/.config/nfua/taskbar/config.json` (honouring `$NFUA_TASKBAR_CONFIG_DIR`).
pub fn taskbar_config_path() -> PathBuf {
    if let Ok(d) = std::env::var("NFUA_TASKBAR_CONFIG_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d).join("config.json");
        }
    }
    paths::app_dir(XdgKind::Config, "taskbar")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar"))
        .join("config.json")
}

/// Resolve the clipboard tray icon RGB ink from explicit `shell/theme.json` and
/// `taskbar/config.json` paths so light/pastel taskbars get crisp dark ink and dark taskbars
/// get crisp light ink.
pub fn clipboard_tray_ink_from_files(
    shell_theme_path: &Path,
    taskbar_cfg_path: &Path,
) -> (u8, u8, u8) {
    let shell_map = config::read(shell_theme_path);
    let tb_map = config::read(taskbar_cfg_path);

    let tb_bg = config::get_in(&tb_map, "colors.background")
        .or_else(|| tb_map.get("colors.background"))
        .and_then(Value::as_str)
        .and_then(theme::hex_to_rgb);
    let shell_tb_bg = shell_map
        .get("taskbar_bg")
        .and_then(Value::as_str)
        .and_then(theme::hex_to_rgb);
    let tb_text = config::get_in(&tb_map, "colors.text")
        .or_else(|| tb_map.get("colors.text"))
        .and_then(Value::as_str)
        .and_then(theme::hex_to_rgb);

    let resolve_for_bg = |bar_bg: (u8, u8, u8)| -> (u8, u8, u8) {
        if let Some(text_rgb) = tb_text {
            if theme::contrast_ratio_rgb(text_rgb, bar_bg) >= 4.5 {
                return text_rgb;
            }
        }
        theme::contrast_ink(bar_bg)
    };

    if let Some(bar_bg) = tb_bg {
        return resolve_for_bg(bar_bg);
    }

    let accent_bar = tb_map
        .get("accent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if accent_bar {
        let accent_rgb = config::get_in(&tb_map, "colors.accent")
            .or_else(|| tb_map.get("colors.accent"))
            .and_then(Value::as_str)
            .and_then(theme::hex_to_rgb)
            .or_else(|| {
                shell_map
                    .get("accent")
                    .and_then(Value::as_str)
                    .and_then(theme::hex_to_rgb)
            })
            .or_else(|| theme::hex_to_rgb(theme::DEFAULT_ACCENT))
            .unwrap_or((0x00, 0x78, 0xd7));
        return theme::contrast_ink(accent_rgb);
    }

    if let Some(bar_bg) = shell_tb_bg {
        return resolve_for_bg(bar_bg);
    }

    let mode = shell_map
        .get("shell")
        .and_then(Value::as_str)
        .and_then(ThemeMode::from_str_opt)
        .or_else(|| {
            shell_map
                .get("mode")
                .and_then(Value::as_str)
                .and_then(ThemeMode::from_str_opt)
        })
        .unwrap_or(ThemeMode::Dark);
    match mode {
        ThemeMode::Light => (0x1a, 0x1d, 0x26),
        ThemeMode::Dark => (0xff, 0xff, 0xff),
    }
}

/// Resolve the clipboard tray icon RGB ink for the live shell and taskbar configuration.
pub fn clipboard_tray_ink_for_theme() -> (u8, u8, u8) {
    clipboard_tray_ink_from_files(&theme::theme_file(), &taskbar_config_path())
}

struct TrayIconState {
    ink: (u8, u8, u8),
    pixmaps: Vec<(i32, i32, Vec<u8>)>,
}

struct SniObject {
    icon: Arc<Mutex<TrayIconState>>,
    tx: mpsc::Sender<TrayAction>,
    wake_tx: RawFd,
}

impl SniObject {
    fn notify_main(&self, act: TrayAction) {
        let _ = self.tx.send(act);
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
        "ApplicationStatus".into()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        "nfua-clipboard".into()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        i18n::tr("Clipboard history").into()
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
        match self.icon.lock() {
            Ok(g) => g.pixmaps.clone(),
            Err(e) => e.into_inner().pixmaps.clone(),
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
        (
            String::new(),
            Vec::new(),
            i18n::tr("Clipboard history").into(),
            String::new(),
        )
    }

    fn activate(&self, x: i32, y: i32) {
        self.notify_main(TrayAction::Toggle(x, y));
    }

    fn secondary_activate(&self, x: i32, y: i32) {
        self.notify_main(TrayAction::Toggle(x, y));
    }

    fn context_menu(&self, x: i32, y: i32) {
        self.notify_main(TrayAction::Toggle(x, y));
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

struct ClipboardDbusBackend {
    snap: Arc<Mutex<ClipboardBusSnapshot>>,
    tx: mpsc::Sender<TrayAction>,
    wake_tx: RawFd,
}

impl ClipboardDbusBackend {
    fn wake(&self) {
        let b = 1u8;
        unsafe {
            let _ = libc::write(self.wake_tx, (&b as *const u8).cast::<libc::c_void>(), 1);
        }
    }

    fn set_text_impl(&self, text: String) {
        if lockwatch::is_session_locked() {
            return;
        }
        if let Ok(mut g) = self.snap.lock() {
            g.current_text = text.clone();
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(TrayAction::DbusSetText(text, Some(ack_tx)));
        self.wake();
        let _ = ack_rx.recv_timeout(Duration::from_millis(500));
    }

    fn get_text_impl(&self) -> String {
        if lockwatch::is_session_locked() {
            return String::new();
        }
        self.snap
            .lock()
            .map(|g| g.current_text.clone())
            .unwrap_or_default()
    }

    fn history_impl(&self) -> Vec<String> {
        if lockwatch::is_session_locked() {
            return Vec::new();
        }
        self.snap
            .lock()
            .map(|g| g.previews.clone())
            .unwrap_or_default()
    }

    fn history_item_impl(&self, i: i32) -> String {
        if i < 0 || lockwatch::is_session_locked() {
            return String::new();
        }
        self.snap
            .lock()
            .ok()
            .and_then(|g| g.full_texts.get(i as usize).cloned())
            .unwrap_or_default()
    }

    fn send_simple(&self, act: TrayAction) {
        if lockwatch::is_session_locked()
            && !matches!(act, TrayAction::DbusHide | TrayAction::DbusClear | TrayAction::DbusClearClipboard)
        {
            return;
        }
        let _ = self.tx.send(act);
        self.wake();
    }

    fn pin_impl(&self, i: i32, want: bool) -> bool {
        if i < 0 || lockwatch::is_session_locked() {
            return false;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(TrayAction::DbusPin(i as usize, want, ack_tx));
        self.wake();
        ack_rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
    }
}

struct LegacyClipboardIface {
    inner: Arc<ClipboardDbusBackend>,
}

#[interface(name = "net.local.Clipboard")]
impl LegacyClipboardIface {
    #[zbus(name = "SetText")]
    fn set_text(&self, text: String) {
        self.inner.set_text_impl(text);
    }

    #[zbus(name = "GetText")]
    fn get_text(&self) -> String {
        self.inner.get_text_impl()
    }

    #[zbus(name = "History")]
    fn history(&self) -> Vec<String> {
        self.inner.history_impl()
    }

    #[zbus(name = "HistoryItem")]
    fn history_item(&self, i: i32) -> String {
        self.inner.history_item_impl(i)
    }

    #[zbus(name = "Show")]
    fn show(&self) {
        self.inner.send_simple(TrayAction::DbusShow);
    }

    #[zbus(name = "Hide")]
    fn hide(&self) {
        self.inner.send_simple(TrayAction::DbusHide);
    }

    #[zbus(name = "Toggle")]
    fn toggle(&self) {
        self.inner.send_simple(TrayAction::DbusToggle);
    }

    #[zbus(name = "ShowEmoji")]
    fn show_emoji(&self) {
        self.inner.send_simple(TrayAction::DbusShowEmoji);
    }

    #[zbus(name = "Pin")]
    fn pin(&self, i: i32) -> bool {
        self.inner.pin_impl(i, true)
    }

    #[zbus(name = "Unpin")]
    fn unpin(&self, i: i32) -> bool {
        self.inner.pin_impl(i, false)
    }

    #[zbus(name = "ClearClipboard")]
    fn clear_clipboard(&self) {
        self.inner.send_simple(TrayAction::DbusClearClipboard);
    }

    #[zbus(name = "Clear")]
    fn clear(&self) {
        self.inner.send_simple(TrayAction::DbusClear);
    }
}

struct NfuaClipboardIface {
    inner: Arc<ClipboardDbusBackend>,
}

#[interface(name = "io.github.nfuaos.Clipboard")]
impl NfuaClipboardIface {
    #[zbus(name = "SetText")]
    fn set_text(&self, text: String) {
        self.inner.set_text_impl(text);
    }

    #[zbus(name = "GetText")]
    fn get_text(&self) -> String {
        self.inner.get_text_impl()
    }

    #[zbus(name = "History")]
    fn history(&self) -> Vec<String> {
        self.inner.history_impl()
    }

    #[zbus(name = "HistoryItem")]
    fn history_item(&self, i: i32) -> String {
        self.inner.history_item_impl(i)
    }

    #[zbus(name = "Show")]
    fn show(&self) {
        self.inner.send_simple(TrayAction::DbusShow);
    }

    #[zbus(name = "Hide")]
    fn hide(&self) {
        self.inner.send_simple(TrayAction::DbusHide);
    }

    #[zbus(name = "Toggle")]
    fn toggle(&self) {
        self.inner.send_simple(TrayAction::DbusToggle);
    }

    #[zbus(name = "ShowEmoji")]
    fn show_emoji(&self) {
        self.inner.send_simple(TrayAction::DbusShowEmoji);
    }

    #[zbus(name = "Pin")]
    fn pin(&self, i: i32) -> bool {
        self.inner.pin_impl(i, true)
    }

    #[zbus(name = "Unpin")]
    fn unpin(&self, i: i32) -> bool {
        self.inner.pin_impl(i, false)
    }

    #[zbus(name = "ClearClipboard")]
    fn clear_clipboard(&self) {
        self.inner.send_simple(TrayAction::DbusClearClipboard);
    }

    #[zbus(name = "Clear")]
    fn clear(&self) {
        self.inner.send_simple(TrayAction::DbusClear);
    }
}

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
/// Re-check period used only when the `NameOwnerChanged` subscription is unavailable.
const FALLBACK_RECHECK: Duration = Duration::from_secs(5);

/// Shared wake flags of the tray worker (guarded by one mutex + condvar).
#[derive(Debug, Default)]
struct TrayFlags {
    /// The owner of `org.kde.StatusNotifierWatcher` changed: re-register.
    recheck: bool,
    /// The tray icon pixmap changed: emit `org.kde.StatusNotifierItem.NewIcon`.
    dirty_icon: bool,
    /// Active UI locale changed: emit `NewTitle` / `NewToolTip`.
    dirty_locale: bool,
    /// The tray is being dropped: leave the worker loop.
    stop: bool,
}

/// Subscribe to `NameOwnerChanged` for the SNI watcher on a helper thread that raises
/// `TrayFlags::recheck` for each change. The thread ends when the connection is closed.
/// Returns false when the subscription could not be set up (caller then polls slowly).
fn spawn_watcher_listener(conn: &BusConn, flags: Arc<(Mutex<TrayFlags>, Condvar)>) -> bool {
    let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(conn) else {
        return false;
    };
    let Ok(it) = proxy.receive_name_owner_changed_with_args(&[(0, WATCHER_NAME)]) else {
        return false;
    };
    thread::Builder::new()
        .name("nfua-clipboard-sniw".into())
        .spawn(move || {
            for _sig in it {
                let (lock, cv) = &*flags;
                let mut g = match lock.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                if g.stop {
                    break;
                }
                g.recheck = true;
                cv.notify_all();
            }
        })
        .is_ok()
}

pub struct ClipboardTray {
    rx: mpsc::Receiver<TrayAction>,
    snap: Arc<Mutex<ClipboardBusSnapshot>>,
    icon: Arc<Mutex<TrayIconState>>,
    stop: Arc<(Mutex<TrayFlags>, Condvar)>,
    wake_rx: RawFd,
    wake_tx: RawFd,
    worker: Option<JoinHandle<()>>,
}

impl ClipboardTray {
    pub fn start(initial_snap: ClipboardBusSnapshot) -> Option<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return None;
        }
        let wake_rx = fds[0];
        let wake_tx = fds[1];

        let service_name = format!("org.kde.StatusNotifierItem-{}-clip", std::process::id());
        let initial_ink = clipboard_tray_ink_for_theme();
        let icon = Arc::new(Mutex::new(TrayIconState {
            ink: initial_ink,
            pixmaps: build_clipboard_pixmaps_ink(initial_ink),
        }));
        let icon_t = Arc::clone(&icon);
        let (tx, rx) = mpsc::channel();
        let snap = Arc::new(Mutex::new(initial_snap));
        let snap_t = Arc::clone(&snap);
        let stop = Arc::new((Mutex::new(TrayFlags::default()), Condvar::new()));
        let stop_t = Arc::clone(&stop);

        let worker = match thread::Builder::new()
            .name("nfua-clipboard-tray".into())
            .spawn(move || {
                let backend = Arc::new(ClipboardDbusBackend {
                    snap: snap_t,
                    tx: tx.clone(),
                    wake_tx,
                });
                let obj = SniObject {
                    icon: icon_t,
                    tx,
                    wake_tx,
                };
                let Ok(builder) = BusBuilder::session() else {
                    return;
                };
                let Ok(builder) = builder.name(service_name.as_str()) else {
                    return;
                };
                let builder = builder.allow_name_replacements(false).replace_existing_names(false);
                let Ok(builder) = builder.serve_at("/StatusNotifierItem", obj) else {
                    return;
                };
                let Ok(builder) = builder.serve_at(
                    "/Clipboard",
                    LegacyClipboardIface {
                        inner: Arc::clone(&backend),
                    },
                ) else {
                    return;
                };
                let Ok(builder) = builder.serve_at(
                    "/io/github/nfuaos/Clipboard",
                    NfuaClipboardIface { inner: backend },
                ) else {
                    return;
                };
                let Ok(conn) = builder.build() else {
                    return;
                };
                // DoNotQueue only: never steal the singleton names from a running instance.
                let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
                let _ = conn.request_name_with_flags("net.local.Clipboard", flags);
                let _ = conn.request_name_with_flags("io.github.nfuaos.Clipboard", flags);

                // Event-driven watcher tracking: a `NameOwnerChanged` subscription for
                // `org.kde.StatusNotifierWatcher` wakes this thread only when the taskbar
                // (re)starts, so the tray costs zero wakeups while idle. Without the
                // subscription (very old buses) fall back to a slow 5 s re-check.
                let event_driven = spawn_watcher_listener(&conn, Arc::clone(&stop_t));
                let mut registered_owner: Option<String> = None;
                loop {
                    match query_watcher_owner(&conn) {
                        Some(owner) => {
                            if registered_owner.as_deref() != Some(owner.as_str()) {
                                if register_with_watcher(&conn, &service_name) {
                                    registered_owner = Some(owner);
                                } else {
                                    registered_owner = None;
                                }
                            }
                        }
                        None => {
                            registered_owner = None;
                        }
                    }

                    let (emit_icon, emit_locale) = {
                        let (lock, _) = &*stop_t;
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(e) => e.into_inner(),
                        };
                        (
                            std::mem::take(&mut guard.dirty_icon),
                            std::mem::take(&mut guard.dirty_locale),
                        )
                    };
                    if (emit_icon || emit_locale) && registered_owner.is_some() {
                        if let Ok(iface_ref) =
                            conn.object_server().interface::<_, SniObject>("/StatusNotifierItem")
                        {
                            let emitter = iface_ref.signal_emitter();
                            if emit_icon {
                                let _ = zbus::block_on(SniObject::new_icon(emitter));
                            }
                            if emit_locale {
                                let _ = zbus::block_on(SniObject::new_title(emitter));
                                let _ = zbus::block_on(SniObject::new_tool_tip(emitter));
                            }
                        }
                    }

                    let (lock, cv) = &*stop_t;
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    let deadline = std::time::Instant::now() + FALLBACK_RECHECK;
                    while !guard.stop && !guard.recheck && !guard.dirty_icon && !guard.dirty_locale {
                        if event_driven {
                            guard = match cv.wait(guard) {
                                Ok(g) => g,
                                Err(e) => e.into_inner(),
                            };
                        } else {
                            let left = deadline.saturating_duration_since(std::time::Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            guard = match cv.wait_timeout(guard, left) {
                                Ok((g, _)) => g,
                                Err(e) => e.into_inner().0,
                            };
                        }
                    }
                    if guard.stop {
                        break;
                    }
                    guard.recheck = false;
                }
                // Close the bus connection explicitly: the listener thread holds a clone, so a
                // plain drop would keep our names (and the socket) alive until it notices.
                let _ = conn.close();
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
            snap,
            icon,
            stop,
            wake_rx,
            wake_tx,
            worker: Some(worker),
        })
    }

    /// Re-check the shell/taskbar theme and update the SNI `IconPixmap` + emit
    /// `org.kde.StatusNotifierItem.NewIcon` whenever the icon ink changed.
    pub fn refresh_theme_icon(&self) -> bool {
        let next_ink = clipboard_tray_ink_for_theme();
        let changed = {
            let mut g = match self.icon.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if g.ink == next_ink {
                false
            } else {
                g.ink = next_ink;
                g.pixmaps = build_clipboard_pixmaps_ink(next_ink);
                true
            }
        };
        if changed {
            let (lock, cv) = &*self.stop;
            let mut g = match lock.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            g.dirty_icon = true;
            cv.notify_all();
        }
        changed
    }

    /// Notify StatusNotifierHost that the localized tray title and tooltip changed.
    pub fn refresh_locale(&self) {
        let (lock, cv) = &*self.stop;
        let mut g = match lock.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g.dirty_locale = true;
        cv.notify_all();
    }

    pub fn update_snapshot(&self, next: ClipboardBusSnapshot) {
        if let Ok(mut g) = self.snap.lock() {
            *g = next;
        }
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

impl Drop for ClipboardTray {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.stop;
            let mut stopped = match lock.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            stopped.stop = true;
            cv.notify_all();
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
    fn test_clipboard_pixmaps_16_and_32() {
        let maps = build_clipboard_pixmaps();
        assert_eq!(maps.len(), 2);
        assert_eq!((maps[0].0, maps[0].1), (16, 16));
        assert_eq!(maps[0].2.len(), 16 * 16 * 4);
        assert_eq!((maps[1].0, maps[1].1), (32, 32));
        assert_eq!(maps[1].2.len(), 32 * 32 * 4);

        // Top-left corner pixel (0, 0) must be fully transparent
        assert_eq!(&maps[0].2[0..4], &[0, 0, 0, 0]);
        assert_eq!(&maps[1].2[0..4], &[0, 0, 0, 0]);

        // Clip top pixel at (6, 1) on 16x16 must be opaque white [A, R, G, B]
        let off16 = (16 + 6) * 4;
        assert_eq!(&maps[0].2[off16..off16 + 4], &[0xff, 0xff, 0xff, 0xff]);

        // All three interior lines at y = 6, 9, 12 on 16x16 must be opaque white at x = 6
        for y in [6usize, 9, 12] {
            let off = (y * 16 + 6) * 4;
            assert_eq!(&maps[0].2[off..off + 4], &[0xff, 0xff, 0xff, 0xff]);
        }
    }

    fn temp_theme_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nfua-clip-tray-theme-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_tray_ink_dark_obsidian_vs_light_and_pastel_themes() {
        let dir = temp_theme_dir("themes");
        let shell_p = dir.join("theme.json");
        let tb_p = dir.join("taskbar-config.json");

        // 1. NFUA Obsidian (dark) -> light/white ink (>= 10:1 on #0b1018)
        std::fs::write(
            &shell_p,
            r##"{"shell":"dark","mode":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        std::fs::write(&tb_p, r##"{"accent":false}"##).unwrap();
        let obsidian_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert_eq!(obsidian_ink, (0xff, 0xff, 0xff));
        assert!(
            theme::contrast_ratio_rgb(obsidian_ink, (0x0b, 0x10, 0x18)) >= 10.0,
            "obsidian ink contrast too low: {obsidian_ink:?}"
        );

        // 2. Sky Pastel (light) -> dark ink (>= 7:1 on #e5effb)
        std::fs::write(
            &shell_p,
            r##"{"shell":"light","mode":"light","taskbar_bg":"#e0ebf7","accent":"#5b8def"}"##,
        )
        .unwrap();
        std::fs::write(
            &tb_p,
            r##"{"accent":false,"colors":{"background":"#e5effb","text":"#1e2a38"}}"##,
        )
        .unwrap();
        let sky_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert_ne!(sky_ink, (0xff, 0xff, 0xff));
        assert!(
            theme::contrast_ratio_rgb(sky_ink, (0xe5, 0xef, 0xfb)) >= 7.0,
            "sky pastel ink contrast too low: {sky_ink:?}"
        );

        // 3. Warm Cream -> dark ink (>= 7:1 on #efe4d2)
        std::fs::write(
            &shell_p,
            r##"{"shell":"light","mode":"light","taskbar_bg":"#efe4d2","accent":"#c85a32"}"##,
        )
        .unwrap();
        std::fs::write(
            &tb_p,
            r##"{"accent":false,"colors":{"background":"#efe4d2","text":"#2c241e"}}"##,
        )
        .unwrap();
        let warm_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert!(
            theme::contrast_ratio_rgb(warm_ink, (0xef, 0xe4, 0xd2)) >= 7.0,
            "warm cream ink contrast too low: {warm_ink:?}"
        );

        // 4. Sakura Pastel -> dark ink (>= 7:1 on #fae8f0)
        std::fs::write(
            &shell_p,
            r##"{"shell":"light","mode":"light","taskbar_bg":"#fae8f0","accent":"#d96b90"}"##,
        )
        .unwrap();
        std::fs::write(
            &tb_p,
            r##"{"accent":false,"colors":{"background":"#fae8f0","text":"#2e222b"}}"##,
        )
        .unwrap();
        let sakura_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert!(
            theme::contrast_ratio_rgb(sakura_ink, (0xfa, 0xe8, 0xf0)) >= 7.0,
            "sakura pastel ink contrast too low: {sakura_ink:?}"
        );

        // 5. Latte Linen -> dark ink (>= 7:1 on #e5dac9)
        std::fs::write(
            &shell_p,
            r##"{"shell":"light","mode":"light","taskbar_bg":"#e5dac9","accent":"#5e7a52"}"##,
        )
        .unwrap();
        std::fs::write(
            &tb_p,
            r##"{"accent":false,"colors":{"background":"#e5dac9","text":"#261e18"}}"##,
        )
        .unwrap();
        let latte_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert!(
            theme::contrast_ratio_rgb(latte_ink, (0xe5, 0xda, 0xc9)) >= 7.0,
            "latte linen ink contrast too low: {latte_ink:?}"
        );

        // 6. Plain shell: "light" (no taskbar background) -> crisp dark ink (0x1a, 0x1d, 0x26)
        std::fs::write(&shell_p, r##"{"shell":"light"}"##).unwrap();
        std::fs::write(&tb_p, r##"{}"##).unwrap();
        let plain_light_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert_eq!(plain_light_ink, (0x1a, 0x1d, 0x26));
        for bg in [
            (0xe5, 0xef, 0xfb),
            (0xef, 0xe4, 0xd2),
            (0xfa, 0xe8, 0xf0),
        ] {
            assert!(
                theme::contrast_ratio_rgb(plain_light_ink, bg) >= 7.0,
                "plain light ink contrast too low on {bg:?}"
            );
        }

        // 7. Low-contrast colors.text on light taskbar falls back to contrast_ink
        std::fs::write(&shell_p, r##"{"shell":"light"}"##).unwrap();
        std::fs::write(
            &tb_p,
            r##"{"colors":{"background":"#e5effb","text":"#ffffff"}}"##,
        )
        .unwrap();
        let fallback_ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert!(theme::contrast_ratio_rgb(fallback_ink, (0xe5, 0xef, 0xfb)) >= 7.0);

        // 8. Accent taskbar uses contrast_ink(accent_rgb)
        std::fs::write(&shell_p, r##"{"shell":"dark","accent":"#ffd700"}"##).unwrap();
        std::fs::write(&tb_p, r##"{"accent":true}"##).unwrap();
        assert_eq!(
            clipboard_tray_ink_from_files(&shell_p, &tb_p),
            theme::contrast_ink((0xff, 0xd7, 0x00))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_light_theme_argb32_pixmap_paints_dark_ink_not_white() {
        let dir = temp_theme_dir("pixmap");
        let shell_p = dir.join("theme.json");
        let tb_p = dir.join("taskbar-config.json");
        std::fs::write(&shell_p, r##"{"shell":"light"}"##).unwrap();
        std::fs::write(
            &tb_p,
            r##"{"colors":{"background":"#e5effb","text":"#1e2a38"}}"##,
        )
        .unwrap();

        let ink = clipboard_tray_ink_from_files(&shell_p, &tb_p);
        assert_eq!(ink, (0x1e, 0x2a, 0x38));
        let maps = build_clipboard_pixmaps_ink(ink);
        assert_eq!(maps.len(), 2);

        // Clip top pixel (6, 1) and three interior lines (y = 6, 9, 12 at x = 6) on 16x16
        for (x, y) in [(6usize, 1usize), (6, 6), (6, 9), (6, 12)] {
            let off = (y * 16 + x) * 4;
            let px = &maps[0].2[off..off + 4];
            assert_eq!(px, &[0xff, ink.0, ink.1, ink.2]);
            assert_ne!(px, &[0xff, 0xff, 0xff, 0xff]);
        }

        // Verify 32x32 also paints dark ink (never pure white) on opaque pixels
        let opaque_32: Vec<&[u8; 4]> = maps[1]
            .2
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] == 0xff)
            .collect();
        assert!(!opaque_32.is_empty());
        assert!(opaque_32
            .iter()
            .all(|p| (p[1], p[2], p[3]) == (ink.0, ink.1, ink.2)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
