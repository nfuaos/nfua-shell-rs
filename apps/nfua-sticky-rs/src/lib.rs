//! `nfua-sticky-rs`: 1:1 native Rust Sticky Notes for NFUA OS.
//!
//! Full parity with Python `nfua-sticky`:
//! - Frameless coloured sticky note windows (6 colours: yellow, green, pink, purple, blue, grey;
//!   Dark & Light looks), top strip (colour dot, `+`, `"Copied"` hint, `⋯`, `×`), rich-text editor
//!   (bold, italic, underline, strikethrough, bullets, word wrap, Undo/Redo, X11 CLIPBOARD,
//!   Ukrainian + Latin UTF-8), bottom format bar, edge & corner resize, Keep on top.
//! - Notes List manager window (`Notes` / `Recently deleted` tabs, live search, colour-coded cards).
//! - Exact atomic per-note JSON storage at `~/.local/share/nfua/sticky/notes/<id>.json` and
//!   settings at `~/.config/nfua/sticky/settings.json`.
//! - Single-instance Unix socket IPC + full CLI contract (`--new`, `--notes`, `--list --json`,
//!   `--restore`, `--standalone`, `--status`, `--get`, `--set`, `--keys`, `--quit`).

mod doc;
mod list_win;
mod note_win;
mod popups;
mod store;
mod theme_look;
mod tray;
mod x11_util;

use std::env;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::shm_surface::{self, detect_scale_strict, PhysicalKeys};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeTarget};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Mapping, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::list_win::{ListAction, NotesListWindow};
use crate::note_win::{NoteAction, NoteWindow};
use crate::store::{NoteRecord, StickySettings, APP, DISPLAY_NAME, VERSION};
use crate::theme_look::{current_accent_rgb, Rgb};
use crate::tray::{StickyTray, TrayAction};
use crate::x11_util::{ClipboardData, HiDpiCursors, X11Atoms};

static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the SIGTERM / SIGINT self-pipe (`-1` until created). The handler writes one byte
/// so a `poll(2)` that sleeps without a timeout still wakes up and exits; the pipe is never
/// drained because any signal ends the app.
static SIG_WAKE_TX: AtomicI32 = AtomicI32::new(-1);
static SIG_WAKE_RX: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_TX.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: write(2) is async-signal-safe; a full non-blocking pipe just drops the byte.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// True once SIGTERM / SIGINT asked the app to quit (popups cancel themselves on it).
pub(crate) fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Block until the X connection `xfd` has data or a quit signal arrived. Used by the blocking
/// popup loops, which have no timers of their own, so an open menu costs no idle wakeups.
///
/// An event x11rb already buffered (read while waiting for a reply) never makes the socket
/// readable again, so it is returned straight away instead of sleeping on it. `Err(())` means
/// the X connection is gone: the caller must stop instead of spinning on a hung-up socket.
pub(crate) fn wait_x_or_signal_until(
    conn: &RustConnection,
    xfd: i32,
    deadline: Option<Instant>,
) -> Result<Option<Event>, ()> {
    match conn.poll_for_event() {
        Ok(Some(ev)) => return Ok(Some(ev)),
        Ok(None) => {}
        Err(_) => return Err(()),
    }
    let mut pfds = [
        libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: SIG_WAKE_RX.load(Ordering::SeqCst), events: libc::POLLIN, revents: 0 },
    ];
    let n = if pfds[1].fd >= 0 { 2 } else { 1 };
    let timeout_ms = poll_timeout_ms(deadline, Instant::now());
    // SAFETY: `pfds` is a valid array of `n` pollfd structs.
    unsafe {
        libc::poll(pfds.as_mut_ptr(), n, timeout_ms);
    }
    if x_fd_hung_up(pfds[0].revents) {
        return Err(());
    }
    Ok(None)
}

pub(crate) fn wait_x_or_signal(conn: &RustConnection, xfd: i32) -> Result<Option<Event>, ()> {
    wait_x_or_signal_until(conn, xfd, None)
}

/// True when `poll(2)` reports the X socket as closed or broken.
fn x_fd_hung_up(revents: libc::c_short) -> bool {
    revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

fn install_signal_wake_pipe() {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0 {
        SIG_WAKE_RX.store(fds[0], Ordering::SeqCst);
        SIG_WAKE_TX.store(fds[1], Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchMode {
    Show,
    New(String),
    NotesList,
    Restore,
}

struct LaunchOpts {
    mode: LaunchMode,
    standalone: bool,
    colour_override: Option<String>,
    theme_override: Option<String>,
    shot_note: Option<PathBuf>,
    shot_list: Option<PathBuf>,
}

const HELP_TEXT: &str = "\
Sticky Notes (NFUA OS): small quick notes on the desktop.

    nfua-sticky                 bring up the open notes (none open: the notes list; no notes at
                                all: a new note)
    nfua-sticky --new [TEXT]    a new note (with TEXT in it)
    nfua-sticky --notes         the notes list (search, open, delete, recently deleted)
    nfua-sticky --restore       at sign-in: reopen the notes that were open (exits 0 when 0 open
                                notes or restore is off)
    nfua-sticky --standalone    run isolated without connecting to a running instance
    nfua-sticky --list --json   every note as JSON (read only; also from an agent session)
    nfua-sticky --status | --get KEY | --set KEY=VALUE | --keys
    nfua-sticky --quit          save every note and stop (open notes come back at the next start)
    nfua-sticky --version

Settings (--get / --set): theme (follow / light / dark), colour (of a new note), tray, restore,
font_size. Everything that writes is refused from an agent session.";

fn stopped_status() -> Map<String, Value> {
    let (notes, bad) = store::load_all();
    let settings = StickySettings::load();
    let saved_notes = notes.iter().filter(|d| d.deleted.is_none()).count();
    let open_at_start = notes
        .iter()
        .filter(|d| d.open && d.deleted.is_none())
        .count();
    let recently_deleted = notes.iter().filter(|d| d.deleted.is_some()).count();
    let mut m = Map::new();
    m.insert("visible_notes".into(), json!(0));
    m.insert("tray".into(), json!(false));
    m.insert("saved_notes".into(), json!(saved_notes));
    m.insert("open_at_start".into(), json!(open_at_start));
    m.insert("recently_deleted".into(), json!(recently_deleted));
    m.insert("unreadable".into(), json!(bad.len()));
    let eff = if settings.effective_light() { "light" } else { "dark" };
    m.insert("theme".into(), json!(eff));
    m.insert("theme_which".into(), json!("apps"));
    m
}

struct AppState {
    conn: RustConnection,
    screen_num: usize,
    root: u32,
    depth: u8,
    scale: f32,
    atoms: X11Atoms,
    pkeys: PhysicalKeys,
    tkeys: x11_util::TextKeys,
    text: TextEngine,
    icons: IconLoader,
    cursors: HiDpiCursors,
    settings: StickySettings,
    theme_override: Option<String>,
    light: bool,
    accent: Rgb,
    notes: Vec<NoteWindow>,
    list_win: Option<NotesListWindow>,
    tray: Option<StickyTray>,
    clip: ClipboardData,
    quitting: bool,
    bypass_gate: bool,
    last_error: String,
    last_theme_check: Instant,
}

impl AppState {
    fn s(&self, v: i32) -> i32 {
        ((v as f32) * self.scale).round() as i32
    }

    fn effective_light(&self) -> bool {
        match self.theme_override.as_deref() {
            Some("light") => true,
            Some("dark") => false,
            _ => self.settings.effective_light(),
        }
    }

    /// Re-read the keyboard layout after a keymap change (layout added / removed, `setxkbmap`).
    fn reload_keymaps(&mut self) {
        self.pkeys = PhysicalKeys::from_connection(&self.conn);
        self.tkeys = x11_util::TextKeys::from_connection(&self.conn);
    }

    fn refresh_theme_and_fonts(&mut self) -> bool {
        let mut changed = false;
        let new_light = self.effective_light();
        let new_accent = current_accent_rgb();
        let new_mode = match theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        };
        if new_light != self.light || new_accent != self.accent {
            self.light = new_light;
            self.accent = new_accent;
            changed = true;
        }
        if self.text.mode() != new_mode {
            self.text.set_mode(new_mode);
            changed = true;
        }
        changed
    }

    fn new_place(&self, near: Option<[i32; 4]>) -> [i32; 4] {
        let w = self.s(300);
        let h = self.s(280);
        let wa = x11_util::workarea(&self.conn, self.screen_num, &self.atoms);
        let gap = self.s(12);
        if let Some([gx, gy, gw, _gh]) = near {
            if gx + gw + gap + w <= wa[0] + wa[2] {
                return [gx + gw + gap, gy, w, h];
            }
            if gx - gap - w >= wa[0] {
                return [gx - gap - w, gy, w, h];
            }
            return [
                (gx + self.s(28)).min(wa[0] + wa[2] - w).max(wa[0]),
                (gy + self.s(28)).min(wa[1] + wa[3] - h).max(wa[1]),
                w,
                h,
            ];
        }
        let n = self.notes.len() as i32;
        let step = self.s(28) * (n % 8);
        let x = (wa[0] + wa[2] - w - self.s(40) - step).max(wa[0]);
        let y = (wa[1] + self.s(40) + step).min((wa[1] + wa[3] - h).max(wa[1]));
        [x, y, w, h]
    }

    fn flush_all(&mut self) {
        for nw in &mut self.notes {
            nw.flush(&self.conn, self.root, &self.atoms, false, self.bypass_gate);
        }
    }

    fn all_notes_fresh(&mut self) -> (Vec<NoteRecord>, Vec<String>) {
        self.flush_all();
        store::load_all()
    }

    fn refresh_list_if_open(&mut self) {
        if self.list_win.is_some() {
            let (notes, bad) = self.all_notes_fresh();
            if let Some(ref mut lw) = self.list_win {
                lw.update_notes(notes, bad);
                lw.render(&mut self.text, self.light, self.accent);
                lw.present(&self.conn, self.depth);
                let _ = self.conn.flush();
            }
        }
    }

    fn open_note_window(&mut self, note: NoteRecord) -> Option<String> {
        let nid = note.id.clone();
        let def = self.new_place(None);
        match NoteWindow::create(
            &self.conn,
            self.screen_num,
            &self.atoms,
            &mut self.text,
            self.scale,
            self.light,
            self.accent,
            self.settings.font_size,
            note,
            def,
        ) {
            Ok(nw) => {
                x11_util::raise_and_activate(&self.conn, self.root, nw.win, &self.atoms);
                self.notes.push(nw);
                Some(nid)
            }
            Err(e) => {
                self.last_error = e;
                None
            }
        }
    }

    fn create_new_note(&mut self, text: &str, colour: Option<&str>, near: Option<[i32; 4]>) -> Option<String> {
        if !self.bypass_gate {
            if let Some(why) = store::gate_reason() {
                self.last_error = why;
                return None;
            }
        }
        let geom = self.new_place(near);
        let col = colour.unwrap_or(self.settings.colour.as_str());
        let mut note = NoteRecord::new(text, Some(col), Some(geom), None);
        if let Err(e) = store::save_note(&mut note, self.bypass_gate) {
            self.last_error = e;
            return None;
        }
        let nid = self.open_note_window(note)?;
        self.refresh_list_if_open();
        Some(nid)
    }

    fn open_note_by_id(&mut self, nid: &str) -> bool {
        if let Some(nw) = self.notes.iter().find(|n| n.note.id == nid) {
            x11_util::raise_and_activate(&self.conn, self.root, nw.win, &self.atoms);
            return true;
        }
        if !self.bypass_gate {
            if let Some(why) = store::gate_reason() {
                self.last_error = why;
                return false;
            }
        }
        let Some(mut d) = store::load_note(nid) else {
            return false;
        };
        if d.deleted.is_some() {
            return false;
        }
        d.open = true;
        if let Err(e) = store::save_note(&mut d, self.bypass_gate) {
            self.last_error = e;
            return false;
        }
        let ok = self.open_note_window(d).is_some();
        self.refresh_list_if_open();
        ok
    }

    fn open_saved(&mut self) -> usize {
        let (mut notes, _bad) = store::load_all();
        let _ = store::purge_old_deleted(&notes, self.bypass_gate);
        notes.sort_by(|a, b| {
            a.created
                .partial_cmp(&b.created)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut opened = 0usize;
        for d in notes {
            if d.open
                && d.deleted.is_none()
                && !self.notes.iter().any(|w| w.note.id == d.id)
                && self.open_note_window(d).is_some()
            {
                opened += 1;
            }
        }
        opened
    }

    fn show_list(&mut self) {
        if self.list_win.is_some() {
            let (notes, bad) = self.all_notes_fresh();
            if let Some(ref mut lw) = self.list_win {
                lw.update_notes(notes, bad);
                lw.render(&mut self.text, self.light, self.accent);
                lw.present(&self.conn, self.depth);
                x11_util::raise_and_activate(&self.conn, self.root, lw.win, &self.atoms);
            }
            return;
        }
        let (notes, bad) = self.all_notes_fresh();
        match NotesListWindow::create(
            &self.conn,
            self.screen_num,
            &self.atoms,
            &mut self.text,
            self.scale,
            self.light,
            self.accent,
            notes,
            bad,
        ) {
            Ok(lw) => {
                x11_util::raise_and_activate(&self.conn, self.root, lw.win, &self.atoms);
                self.list_win = Some(lw);
            }
            Err(e) => self.last_error = e,
        }
    }

    fn show_all(&mut self) -> &'static str {
        if self.notes.is_empty() {
            self.open_saved();
        }
        if !self.notes.is_empty() {
            for nw in &self.notes {
                x11_util::raise_and_activate(&self.conn, self.root, nw.win, &self.atoms);
            }
            return "notes";
        }
        let (notes, _) = store::load_all();
        let has_active = notes.iter().any(|d| d.deleted.is_none());
        if has_active || (!self.bypass_gate && store::gate_reason().is_some()) {
            self.show_list();
            return "list";
        }
        let _ = self.create_new_note("", None, None);
        "new"
    }

    fn close_note_idx(&mut self, idx: usize, delete: bool) {
        if idx >= self.notes.len() {
            return;
        }
        let mut d = self.notes[idx].snapshot(&self.conn, self.root, &self.atoms);
        if delete && !d.is_empty() && !self.quitting {
            let ok = popups::show_confirm_dialog(
                &self.conn,
                self.screen_num,
                &self.atoms,
                &mut self.text,
                &self.pkeys,
                self.scale,
                self.light,
                self.accent,
                i18n::tr(DISPLAY_NAME),
                i18n::tr("Delete this note?\nIt will be moved to Recently deleted for 7 days."),
                i18n::tr("Delete"),
                true,
            );
            if !ok {
                return;
            }
        }
        let res = if d.is_empty() && !self.quitting {
            store::remove_file(&d.id, self.bypass_gate).map(|_| ())
        } else {
            if !self.quitting {
                d.open = false;
            }
            if delete {
                d.deleted = Some(store::now_unix());
                d.open = false;
            }
            if d.text != self.notes[idx].note.text || d.html != self.notes[idx].note.html {
                d.modified = store::now_unix();
            }
            store::save_note(&mut d, self.bypass_gate)
        };
        if let Err(e) = res {
            self.last_error = e.clone();
            self.notes[idx].last_error = e;
            if !self.quitting {
                return;
            }
        }
        let nw = self.notes.remove(idx);
        nw.destroy(&self.conn, &mut self.cursors);
        let _ = self.conn.flush();
        self.refresh_list_if_open();
    }

    fn close_list(&mut self) {
        if let Some(lw) = self.list_win.take() {
            lw.save_geometry(&self.conn, self.root, &self.atoms);
            lw.destroy(&self.conn, &mut self.cursors);
            let _ = self.conn.flush();
        }
    }

    fn delete_notes_by_ids(&mut self, ids: &[String]) {
        for nid in ids {
            if let Some(idx) = self.notes.iter().position(|w| &w.note.id == nid) {
                self.close_note_idx(idx, true);
                continue;
            }
            if let Some(mut d) = store::load_note(nid) {
                if d.is_empty() {
                    let _ = store::remove_file(nid, self.bypass_gate);
                } else {
                    d.deleted = Some(store::now_unix());
                    d.open = false;
                    let _ = store::save_note(&mut d, self.bypass_gate);
                }
            }
        }
        self.refresh_list_if_open();
    }

    fn restore_notes_by_ids(&mut self, ids: &[String]) {
        for nid in ids {
            if let Some(mut d) = store::load_note(nid) {
                if d.deleted.is_some() {
                    d.deleted = None;
                    d.open = false;
                    let _ = store::save_note(&mut d, self.bypass_gate);
                }
            }
        }
        self.refresh_list_if_open();
    }

    fn forget_notes_by_ids(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let n = ids.len();
        let msg = if n == 1 || i18n::current_locale() != "en" {
            let base = i18n::tr("Delete this note for good? This cannot be undone.");
            if n == 1 {
                base.to_owned()
            } else {
                format!("({n}) {base}")
            }
        } else {
            format!("Delete these {n} notes for good? This cannot be undone.")
        };
        let ok = popups::show_confirm_dialog(
            &self.conn,
            self.screen_num,
            &self.atoms,
            &mut self.text,
            &self.pkeys,
            self.scale,
            self.light,
            self.accent,
            i18n::tr(DISPLAY_NAME),
            &msg,
            i18n::tr("Delete"),
            true,
        );
        if !ok {
            return;
        }
        for nid in ids {
            if self.notes.iter().any(|w| &w.note.id == nid) {
                continue;
            }
            if let Some(d) = store::load_note(nid) {
                if d.deleted.is_some() {
                    let _ = store::remove_file(nid, self.bypass_gate);
                }
            }
        }
        self.refresh_list_if_open();
    }

    fn repaint_all(&mut self) {
        for nw in &mut self.notes {
            nw.render(&mut self.text, self.light, self.accent, self.settings.font_size);
            nw.present(&self.conn, self.depth);
        }
        if let Some(ref mut lw) = self.list_win {
            lw.render(&mut self.text, self.light, self.accent);
            lw.present(&self.conn, self.depth);
        }
        let _ = self.conn.flush();
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("visible_notes".into(), json!(self.notes.len()));
        m.insert(
            "notes".into(),
            json!(self.notes.iter().map(NoteWindow::status_json).collect::<Vec<_>>()),
        );
        m.insert(
            "list".into(),
            self.list_win
                .as_ref()
                .map(NotesListWindow::status_json)
                .unwrap_or_else(|| json!({"visible": false})),
        );
        m.insert("tray".into(), json!(self.settings.tray));
        m.insert(
            "tray_shown".into(),
            json!(self.tray.as_ref().is_some_and(|t| t.is_shown())),
        );
        m.insert(
            "painted".into(),
            json!(self.notes.iter().all(|w| w.painted)
                && self.list_win.as_ref().is_none_or(|l| l.painted)),
        );
        m.insert("last_error".into(), json!(self.last_error));
        m.insert(
            "theme".into(),
            json!(if self.light { "light" } else { "dark" }),
        );
        m.insert("theme_which".into(), json!("apps"));
        m
    }

    fn maybe_quit(&mut self) {
        if self.quitting {
            return;
        }
        if !self.settings.tray && self.notes.is_empty() && self.list_win.is_none() {
            self.quitting = true;
        }
    }

    fn sync_tray(&mut self, allow_tray: bool) {
        if allow_tray && self.settings.tray {
            if self.tray.is_none() {
                self.tray = StickyTray::start();
            }
        } else {
            self.tray = None;
        }
    }

    fn quit_all(&mut self) {
        self.quitting = true;
        self.tray = None;
        while !self.notes.is_empty() {
            self.close_note_idx(0, false);
        }
        self.close_list();
    }

    fn handle_ipc_command(&mut self, line: &str, peer_pid: u32) -> Option<String> {
        let word = line
            .split('\t')
            .next()
            .unwrap_or("")
            .split(' ')
            .next()
            .unwrap_or("");
        let read_only = matches!(word, "STATUS" | "GET" | "LISTJSON" | "PING");
        if !read_only && !self.bypass_gate {
            if let Some(why) = store::peer_gate(peer_pid) {
                return Some(format!("ERR {why}"));
            }
        }
        if line == "PING" {
            return None; // LineServer replies PONG
        }
        let keys = store::key_table();
        let cfg_path = store::settings_path();
        let mut applied_any = false;
        let hook_reply = cli::serve_hook(
            line,
            &keys,
            || config::read(&cfg_path),
            |k, v| {
                let mut patch = Map::new();
                patch.insert(k.to_string(), v.clone());
                let _ = config::merge_write(&cfg_path, &patch, &[], false);
                applied_any = true;
                Ok(())
            },
            || self.status_map(),
        );
        if let Some(reply) = hook_reply {
            if applied_any {
                self.settings = StickySettings::load();
                self.sync_tray(true);
                self.refresh_theme_and_fonts();
                self.repaint_all();
                self.maybe_quit();
            }
            return Some(reply);
        }
        if line == "SHOW" {
            let what = self.show_all();
            return Some(format!("OK {what}"));
        }
        if let Some(rest) = line.strip_prefix("NEW") {
            let txt = rest
                .strip_prefix('\t')
                .unwrap_or("")
                .replace("\\n", "\n");
            return match self.create_new_note(&txt, None, None) {
                Some(nid) => Some(format!("OK {nid}")),
                None => Some(format!(
                    "ERR {}",
                    if self.last_error.is_empty() {
                        "not made"
                    } else {
                        &self.last_error
                    }
                )),
            };
        }
        if line == "LIST" {
            self.show_list();
            return Some("OK".to_string());
        }
        if line == "RESTORE" {
            let n = self.open_saved();
            return Some(format!("OK {n}"));
        }
        if line == "LISTJSON" {
            let (notes, bad) = self.all_notes_fresh();
            return Some(format!("OK {}", store::listing_json(&notes, &bad)));
        }
        if line == "CLOSEALL" {
            while !self.notes.is_empty() {
                self.close_note_idx(0, false);
            }
            self.maybe_quit();
            return Some("OK".to_string());
        }
        if line == "QUIT" {
            self.quitting = true;
            return Some("OK".to_string());
        }
        Some("ERR unknown command".to_string())
    }
}

fn run_gui(opts: LaunchOpts) -> i32 {
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    install_signal_wake_pipe();
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_sig as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_sig as *const () as usize as libc::sighandler_t,
        );
    }

    let sock_path = ipc::socket_path(APP, false);
    let _lock: Option<InstanceLock>;
    let mut server: Option<LineServer> = None;

    if opts.shot_note.is_some() || opts.shot_list.is_some() {
        _lock = None;
    } else if opts.standalone {
        match InstanceLock::acquire_at(&ipc::lock_path(APP), Duration::from_millis(60)) {
            Ok(Some(lk)) => _lock = Some(lk),
            Ok(None) => {
                eprintln!("{APP}: another Sticky Notes instance holds the instance lock");
                return 1;
            }
            Err(e) => {
                eprintln!("{APP}: cannot acquire instance lock: {e}");
                return 1;
            }
        }
    } else {
        match InstanceLock::acquire_at(&ipc::lock_path(APP), Duration::from_millis(60)) {
            Ok(Some(lk)) => {
                _lock = Some(lk);
                server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let cmd = match &opts.mode {
                    LaunchMode::Show => "SHOW".to_string(),
                    LaunchMode::New(t) => format!("NEW\t{}", t.replace('\n', "\\n")),
                    LaunchMode::NotesList => "LIST".to_string(),
                    LaunchMode::Restore => "RESTORE".to_string(),
                };
                return match ipc::ask(&sock_path, &cmd, Duration::from_secs(5)) {
                    AskResult::Reply(r) if r.starts_with("OK") => 0,
                    _ => 1,
                };
            }
            Err(e) => {
                eprintln!("{APP}: cannot acquire instance lock: {e}");
                return 1;
            }
        }
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 error: {e}");
            return 1;
        }
    };
    let root = conn.setup().roots[screen_num].root;
    let depth = conn.setup().roots[screen_num].root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let atoms = match X11Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP}: X11 atoms error: {e}");
            return 1;
        }
    };
    let xkb_event = nfua_common_rs::xkb::enable_xkb_text_input(&conn);
    let pkeys = PhysicalKeys::from_connection(&conn);
    let tkeys = x11_util::TextKeys::from_connection(&conn);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP}: TextEngine failed");
            return 1;
        }
    };
    text.set_mode(match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let icons = IconLoader::new();
    let cursors = HiDpiCursors::new(&conn, root, scale);

    let settings = StickySettings::load();
    let light = match opts.theme_override.as_deref() {
        Some("light") => true,
        Some("dark") => false,
        _ => settings.effective_light(),
    };
    let accent = current_accent_rgb();

    let mut state = AppState {
        conn,
        screen_num,
        root,
        depth,
        scale,
        atoms,
        pkeys,
        tkeys,
        text,
        icons,
        cursors,
        settings,
        theme_override: opts.theme_override,
        light,
        accent,
        notes: Vec::new(),
        list_win: None,
        tray: None,
        clip: ClipboardData::default(),
        quitting: false,
        bypass_gate: false,
        last_error: String::new(),
        last_theme_check: Instant::now(),
    };

    let allow_tray = opts.shot_note.is_none() && opts.shot_list.is_none();
    state.sync_tray(allow_tray);

    // Initial startup mode
    match opts.mode {
        LaunchMode::Restore => {
            if state.settings.restore {
                state.open_saved();
            }
            state.maybe_quit();
        }
        LaunchMode::New(ref txt) => {
            if !opts.standalone && opts.shot_note.is_none() {
                state.open_saved();
            }
            let _ = state.create_new_note(txt, opts.colour_override.as_deref(), None);
        }
        LaunchMode::NotesList => {
            if !opts.standalone && opts.shot_list.is_none() {
                state.open_saved();
            }
            state.show_list();
        }
        LaunchMode::Show => {
            if let Some(ref col) = opts.colour_override {
                let _ = state.create_new_note("", Some(col), None);
            } else {
                state.show_all();
            }
        }
    }

    // Optional instant shot mode for cold-start / CI capture
    if let Some(ref sp) = opts.shot_note {
        if let Some(nw) = state.notes.first() {
            let _ = nw.surf.save_png(sp);
        }
        state.quit_all();
        state.cursors.release(&state.conn);
        return 0;
    }
    if let Some(ref sp) = opts.shot_list {
        if state.list_win.is_none() {
            state.show_list();
        }
        if let Some(ref lw) = state.list_win {
            let _ = lw.surf.save_png(sp);
        }
        state.quit_all();
        state.cursors.release(&state.conn);
        return 0;
    }

    let xfd = state.conn.stream().as_raw_fd();
    let settings_file = store::settings_path();
    let locale_file = i18n::locale_file();
    let mut locale_sig = config::signature(&locale_file);
    let mut theme_watch = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        locale_file.clone(),
        settings_file.clone(),
    ])
    .ok();

    // An event x11rb buffered while rendering (reply requests read the socket) never makes the
    // fd readable again: it is fetched before sleeping and handled first in the next round.
    let mut pending_ev: Option<Event> = None;
    while !state.quitting && !STOP.load(Ordering::SeqCst) {
        // 0. Drain System Tray actions (New Note / Notes List / Show All / Quit / ContextMenu)
        let tray_actions = state
            .tray
            .as_ref()
            .map(StickyTray::drain_actions)
            .unwrap_or_default();
        for act in tray_actions {
            match act {
                TrayAction::NewNote => {
                    let _ = state.create_new_note("", None, None);
                    state.refresh_list_if_open();
                    state.repaint_all();
                }
                TrayAction::NotesList => {
                    state.show_list();
                    state.repaint_all();
                }
                TrayAction::ShowAll => {
                    state.show_all();
                    state.repaint_all();
                }
                TrayAction::Quit => {
                    state.quit_all();
                }
                TrayAction::ContextMenu(rx, ry) => {
                    let items = vec![
                        MenuItem::action("new_note", i18n::tr("New Note")),
                        MenuItem::action("notes_list", i18n::tr("Notes List")),
                        MenuItem::action("show_all", i18n::tr("Show All")),
                        MenuItem::Separator,
                        MenuItem::action("quit", i18n::tr("Quit")),
                    ];
                    if let Some(chosen) = context_menu::show_context_menu(
                        &state.conn,
                        state.screen_num,
                        &mut state.text,
                        &mut state.icons,
                        &items,
                        rx,
                        ry,
                        state.scale,
                        None,
                    ) {
                        match chosen.as_str() {
                            "new_note" => {
                                let _ = state.create_new_note("", None, None);
                                state.refresh_list_if_open();
                                state.repaint_all();
                            }
                            "notes_list" => {
                                state.show_list();
                                state.repaint_all();
                            }
                            "show_all" => {
                                state.show_all();
                                state.repaint_all();
                            }
                            "quit" => state.quit_all(),
                            _ => {}
                        }
                    }
                }
            }
            if state.quitting {
                break;
            }
        }
        if state.quitting {
            break;
        }

        // 1. Drain IPC commands
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, pid| state.handle_ipc_command(line, pid));
            if state.quitting {
                break;
            }
        }

        // 2. Drain all X11 events (coalescing motion events per window for zero-flicker 160 Hz!)
        // Window ids, not indices: an action can close a note and shift the indices.
        let mut dirty_notes: Vec<Window> = Vec::new();
        let mut dirty_list = false;
        let mut last_motion: Option<(u32, i32, i32, i32, i32)> = None;

        while let Some(ev) = pending_ev.take().or_else(|| state.conn.poll_for_event().ok().flatten()) {
            if let Event::MotionNotify(mn) = ev {
                last_motion = Some((
                    mn.event,
                    mn.event_x as i32,
                    mn.event_y as i32,
                    mn.root_x as i32,
                    mn.root_y as i32,
                ));
                continue;
            }
            // Flush any pending coalesced motion before handling discrete events
            if let Some((mw, mx, my, rx, ry)) = last_motion.take() {
                if let Some(idx) = state.notes.iter().position(|n| n.win == mw) {
                    if state.notes[idx].maybe_start_wm_drag(&state.conn, state.root, &state.atoms, rx, ry)
                        || state.notes[idx].update_hover_and_cursor(
                            &state.conn,
                            &mut state.cursors,
                            mx,
                            my,
                            rx,
                            ry,
                        )
                    {
                        dirty_notes.push(state.notes[idx].win);
                    }
                } else if let Some(ref mut lw) = state.list_win {
                    if lw.win == mw && lw.on_motion(&state.conn, &mut state.cursors, mx, my) {
                        dirty_list = true;
                    }
                }
            }

            match ev {
                Event::SelectionRequest(req) => {
                    x11_util::handle_selection_request(&state.conn, &state.atoms, &req, &state.clip);
                }
                Event::Expose(ex) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == ex.window) {
                        dirty_notes.push(state.notes[idx].win);
                    } else if state.list_win.as_ref().is_some_and(|l| l.win == ex.window) {
                        dirty_list = true;
                    }
                }
                Event::ConfigureNotify(cn) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == cn.window) {
                        let og = x11_util::outer_geometry(
                            &state.conn,
                            cn.window,
                            state.root,
                            &state.atoms,
                        )
                        .unwrap_or([cn.x as i32, cn.y as i32, cn.width as i32, cn.height as i32]);
                        if state.notes[idx].on_configure(&state.conn, og[0], og[1], og[2], og[3]) {
                            dirty_notes.push(state.notes[idx].win);
                        }
                    } else if let Some(ref mut lw) = state.list_win {
                        if lw.win == cn.window {
                            let og = x11_util::outer_geometry(
                                &state.conn,
                                cn.window,
                                state.root,
                                &state.atoms,
                            )
                            .unwrap_or([cn.x as i32, cn.y as i32, cn.width as i32, cn.height as i32]);
                            if lw.on_configure(&state.conn, og[0], og[1], og[2], og[3]) {
                                dirty_list = true;
                            }
                        }
                    }
                }
                Event::FocusIn(fi) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == fi.event) {
                        state.notes[idx].focused = true;
                        state.notes[idx].caret_visible = true;
                        state.notes[idx].last_blink = Instant::now();
                        dirty_notes.push(state.notes[idx].win);
                    }
                }
                Event::FocusOut(fo) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == fo.event) {
                        state.notes[idx].focused = false;
                        state.notes[idx].clear_pressed_strip();
                        if state.notes[idx].dirty
                            && state.notes[idx].flush(
                                &state.conn,
                                state.root,
                                &state.atoms,
                                false,
                                state.bypass_gate,
                            )
                        {
                            state.refresh_list_if_open();
                        }
                        dirty_notes.push(state.notes[idx].win);
                    }
                }
                Event::LeaveNotify(ln) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == ln.event) {
                        if state.notes[idx].on_leave() {
                            dirty_notes.push(state.notes[idx].win);
                        }
                    } else if let Some(ref mut lw) = state.list_win {
                        if lw.win == ln.event && lw.on_leave() {
                            dirty_list = true;
                        }
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == state.atoms.wm_protocols
                        && cm.data.as_data32()[0] == state.atoms.wm_delete_window
                    {
                        if let Some(idx) = state.notes.iter().position(|n| n.win == cm.window) {
                            state.close_note_idx(idx, false);
                            state.maybe_quit();
                        } else if state.list_win.as_ref().is_some_and(|l| l.win == cm.window) {
                            state.close_list();
                            state.maybe_quit();
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == br.event) {
                        let (need, act) = state.notes[idx].on_button_release(
                            br.event_x as i32,
                            br.event_y as i32,
                            br.detail,
                        );
                        if need {
                            dirty_notes.push(state.notes[idx].win);
                        }
                        handle_note_action(&mut state, idx, act);
                    } else if let Some(ref mut lw) = state.list_win {
                        if lw.win == br.event && lw.on_button_release() {
                            dirty_list = true;
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == bp.event) {
                        let (need, act) = state.notes[idx].on_button_press(
                            &state.conn,
                            state.screen_num,
                            &state.atoms,
                            &mut state.text,
                            &mut state.icons,
                            &state.pkeys,
                            state.light,
                            state.accent,
                            &mut state.clip,
                            state.bypass_gate,
                            bp.event_x as i32,
                            bp.event_y as i32,
                            bp.root_x as i32,
                            bp.root_y as i32,
                            bp.detail,
                            bp.state,
                        );
                        if need {
                            dirty_notes.push(state.notes[idx].win);
                        }
                        handle_note_action(&mut state, idx, act);
                        // Popups (menus, colour picker, confirm dialogs) eat this note's Leave
                        // events: re-read the pointer so no button stays painted as hovered.
                        if let Some(i) = state.notes.iter().position(|n| n.win == bp.event) {
                            if state.notes[i].resync_hover(&state.conn, &mut state.cursors) {
                                dirty_notes.push(state.notes[i].win);
                            }
                        }
                    } else if let Some(mut lw) = state.list_win.take() {
                        if lw.win == bp.event {
                            let (need, act) = lw.on_button_press(
                                &state.conn,
                                state.screen_num,
                                &mut state.text,
                                &mut state.icons,
                                &state.pkeys,
                                state.light,
                                state.accent,
                                bp.event_x as i32,
                                bp.event_y as i32,
                                bp.root_x as i32,
                                bp.root_y as i32,
                                bp.detail,
                            );
                            state.list_win = Some(lw);
                            if need {
                                dirty_list = true;
                            }
                            handle_list_action(&mut state, act);
                        } else {
                            state.list_win = Some(lw);
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    if let Some(idx) = state.notes.iter().position(|n| n.win == kp.event) {
                        let (need, act) = state.notes[idx].on_key_press(
                            &state.conn,
                            &state.atoms,
                            &state.pkeys,
                            &state.tkeys,
                            &mut state.clip,
                            kp.detail,
                            kp.state,
                        );
                        if need {
                            dirty_notes.push(state.notes[idx].win);
                        }
                        handle_note_action(&mut state, idx, act);
                    } else if let Some(mut lw) = state.list_win.take() {
                        if lw.win == kp.event {
                            let (need, act) =
                                lw.on_key_press(&state.pkeys, &state.tkeys, kp.detail, kp.state);
                            state.list_win = Some(lw);
                            if need {
                                dirty_list = true;
                            }
                            handle_list_action(&mut state, act);
                        } else {
                            state.list_win = Some(lw);
                        }
                    }
                }
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    state.reload_keymaps();
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    state.reload_keymaps();
                }
                _ => {}
            }
        }

        // Flush trailing coalesced motion event
        if let Some((mw, mx, my, rx, ry)) = last_motion.take() {
            if let Some(idx) = state.notes.iter().position(|n| n.win == mw) {
                if state.notes[idx].maybe_start_wm_drag(&state.conn, state.root, &state.atoms, rx, ry)
                    || state.notes[idx].update_hover_and_cursor(
                        &state.conn,
                        &mut state.cursors,
                        mx,
                        my,
                        rx,
                        ry,
                    )
                {
                    dirty_notes.push(state.notes[idx].win);
                }
            } else if let Some(ref mut lw) = state.list_win {
                if lw.win == mw && lw.on_motion(&state.conn, &mut state.cursors, mx, my) {
                    dirty_list = true;
                }
            }
        }

        // 3. Tick debounced auto-save, copied-hint, and caret-blink timers
        let mut any_saved = false;
        for idx in 0..state.notes.len() {
            let (need, saved) = state.notes[idx].tick_timers(
                &state.conn,
                state.root,
                &state.atoms,
                state.bypass_gate,
            );
            if need {
                dirty_notes.push(state.notes[idx].win);
            }
            if saved {
                any_saved = true;
            }
        }
        if any_saved {
            state.refresh_list_if_open();
        }
        if let Some(ref mut lw) = state.list_win {
            if lw.tick_blink() {
                dirty_list = true;
            }
        }

        // 4. Live theme / font / settings check: inotify-driven (zero idle wakeups); a timed
        //    re-read only when inotify is unavailable.
        let mut locale_changed = false;
        let theme_due = match theme_watch.as_mut() {
            Some(w) => {
                let changed = w.drain_changes();
                if changed.contains(&settings_file) {
                    state.settings = StickySettings::load();
                }
                if changed.contains(&locale_file) {
                    locale_changed = true;
                }
                !changed.is_empty()
            }
            None => state.last_theme_check.elapsed() >= Duration::from_millis(THEME_POLL_MS),
        };
        if theme_due {
            state.last_theme_check = Instant::now();
            let lsig = config::signature(&locale_file);
            if locale_changed || lsig != locale_sig {
                locale_sig = lsig;
                i18n::reload_active_locale();
                let title = i18n::tr(DISPLAY_NAME);
                for nw in &state.notes {
                    x11_util::set_window_title(&state.conn, nw.win, &state.atoms, title);
                }
                if let Some(ref lw) = state.list_win {
                    x11_util::set_window_title(&state.conn, lw.win, &state.atoms, title);
                }
                locale_changed = true;
            }
            if state.refresh_theme_and_fonts() || locale_changed {
                state.repaint_all();
                dirty_notes.clear();
                dirty_list = false;
            }
        }

        // 5. Repaint dirty windows atomically
        dirty_notes.sort_unstable();
        dirty_notes.dedup();
        let mut flushed = false;
        for win in dirty_notes {
            if let Some(nw) = state.notes.iter_mut().find(|n| n.win == win) {
                nw.render(&mut state.text, state.light, state.accent, state.settings.font_size);
                nw.present(&state.conn, state.depth);
                flushed = true;
            }
        }
        if dirty_list {
            if let Some(ref mut lw) = state.list_win {
                lw.render(&mut state.text, state.light, state.accent);
                lw.present(&state.conn, state.depth);
                flushed = true;
            }
        }
        if flushed {
            let _ = state.conn.flush();
        }

        if state.quitting || STOP.load(Ordering::SeqCst) {
            break;
        }

        // 6. Single-threaded poll(2) over X11 + IPC socket + SNI tray wake pipe fds
        let mut pfds = Vec::with_capacity(6);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        let sig_rx = SIG_WAKE_RX.load(Ordering::SeqCst);
        if sig_rx >= 0 {
            pfds.push(libc::pollfd {
                fd: sig_rx,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref tr) = state.tray {
            pfds.push(libc::pollfd {
                fd: tr.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        if let Some(ref w) = theme_watch {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let theme_poll_at = theme_watch
            .is_none()
            .then(|| state.last_theme_check + Duration::from_millis(THEME_POLL_MS));
        let deadline = state
            .notes
            .iter()
            .filter_map(NoteWindow::next_deadline)
            .chain(state.list_win.as_ref().and_then(NotesListWindow::next_deadline))
            .chain(theme_poll_at)
            .min();
        match state.conn.poll_for_event() {
            Ok(Some(ev)) => {
                pending_ev = Some(ev);
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("{APP}: X11 connection lost: {e}");
                break;
            }
        }
        let timeout_ms = poll_timeout_ms(deadline, Instant::now());
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if x_fd_hung_up(pfds[0].revents) {
            eprintln!("{APP}: X11 connection closed");
            break;
        }
    }

    state.quit_all();
    state.cursors.release(&state.conn);
    let _ = state.conn.flush();
    0
}

/// The reason text of a refused `QUIT` reply (`ERR …`), if the running instance refused it.
fn quit_refusal(reply: &AskResult) -> Option<&str> {
    match reply {
        AskResult::Reply(r) if r.starts_with("ERR") => {
            Some(r.trim_start_matches("ERR").trim()).filter(|w| !w.is_empty()).or(Some("refused"))
        }
        _ => None,
    }
}

/// Fallback theme re-read period when inotify is unavailable.
const THEME_POLL_MS: u64 = 750;

/// `poll(2)` timeout for the next timer deadline: `-1` (sleep until an fd is ready) when nothing
/// is pending, `0` when a deadline already passed, otherwise the remaining milliseconds rounded
/// up so the loop never wakes a hair early and spins.
fn poll_timeout_ms(deadline: Option<Instant>, now: Instant) -> i32 {
    match deadline {
        None => -1,
        Some(d) => {
            let left = d.saturating_duration_since(now);
            let ms = left.as_micros().div_ceil(1000);
            i32::try_from(ms).unwrap_or(i32::MAX)
        }
    }
}

fn handle_note_action(state: &mut AppState, idx: usize, act: NoteAction) {
    match act {
        NoteAction::None => {}
        NoteAction::NewNoteNear => {
            let near = state.notes.get(idx).map(|n| [n.x, n.y, n.w, n.h]);
            let _ = state.create_new_note("", None, near);
        }
        NoteAction::DuplicateSelf => {
            if let Some(src) = state.notes.get(idx) {
                let text = src.doc.to_plain_text();
                let html = src.doc.to_html();
                let col = src.note.colour.clone();
                let near = Some([src.x, src.y, src.w, src.h]);
                if let Some(nid) = state.create_new_note(&text, Some(&col), near) {
                    if let Some(dst) = state.notes.iter_mut().find(|n| n.note.id == nid) {
                        if !html.trim().is_empty() {
                            dst.doc = doc::NoteDoc::from_html_or_text(&html, &text);
                            dst.note.html = html;
                            dst.dirty = true;
                            let _ = dst.flush(&state.conn, state.root, &state.atoms, true, state.bypass_gate);
                        }
                    }
                    state.refresh_list_if_open();
                    state.repaint_all();
                }
            }
        }
        NoteAction::ShowList => {
            state.show_list();
        }
        NoteAction::CloseSelf => {
            state.close_note_idx(idx, false);
            state.maybe_quit();
        }
        NoteAction::DeleteSelf => {
            state.close_note_idx(idx, true);
            state.maybe_quit();
        }
        NoteAction::ShowAbout => {
            popups::show_about_dialog(
                &state.conn,
                state.screen_num,
                &state.atoms,
                &mut state.text,
                &state.pkeys,
                state.scale,
                state.light,
                state.accent,
            );
            state.repaint_all();
        }
        NoteAction::Saved => {
            state.refresh_list_if_open();
        }
    }
}

fn handle_list_action(state: &mut AppState, act: ListAction) {
    match act {
        ListAction::None => {}
        ListAction::NewNote => {
            let _ = state.create_new_note("", None, None);
        }
        ListAction::OpenNote(nid) => {
            state.open_note_by_id(&nid);
        }
        ListAction::CopyNote(nid, rich) => {
            let rec = state
                .notes
                .iter()
                .find(|n| n.note.id == nid)
                .map(|n| (n.doc.to_plain_text(), n.doc.to_html()))
                .or_else(|| {
                    store::load_note(&nid).map(|r| (r.text, r.html))
                });
            if let Some((plain, html)) = rec {
                if !plain.is_empty() {
                    state.clip.text = plain;
                    state.clip.html = if rich && !html.trim().is_empty() {
                        Some(html)
                    } else {
                        None
                    };
                    if let Some(owner_win) = state
                        .list_win
                        .as_ref()
                        .map(|l| l.win)
                        .or_else(|| state.notes.first().map(|n| n.win))
                    {
                        x11_util::claim_clipboard(&state.conn, owner_win, &state.atoms);
                    }
                }
            }
        }
        ListAction::DuplicateNote(nid) => {
            let rec = state
                .notes
                .iter()
                .find(|n| n.note.id == nid)
                .map(|n| (n.doc.to_plain_text(), n.doc.to_html(), n.note.colour.clone(), Some([n.x, n.y, n.w, n.h])))
                .or_else(|| {
                    store::load_note(&nid).map(|r| (r.text, r.html, r.colour, None))
                });
            if let Some((text, html, col, near)) = rec {
                if let Some(new_id) = state.create_new_note(&text, Some(&col), near) {
                    if let Some(dst) = state.notes.iter_mut().find(|n| n.note.id == new_id) {
                        if !html.trim().is_empty() {
                            dst.doc = doc::NoteDoc::from_html_or_text(&html, &text);
                            dst.note.html = html;
                            dst.dirty = true;
                            let _ = dst.flush(&state.conn, state.root, &state.atoms, true, state.bypass_gate);
                        }
                    }
                    state.refresh_list_if_open();
                    state.repaint_all();
                }
            }
        }
        ListAction::DeleteNotes(ids) => {
            state.delete_notes_by_ids(&ids);
        }
        ListAction::RestoreNotes(ids) => {
            state.restore_notes_by_ids(&ids);
        }
        ListAction::ForgetNotes(ids) => {
            state.forget_notes_by_ids(&ids);
        }
        ListAction::CloseSelf => {
            state.close_list();
            state.maybe_quit();
        }
        ListAction::ShowAbout => {
            popups::show_about_dialog(
                &state.conn,
                state.screen_num,
                &state.atoms,
                &mut state.text,
                &state.pkeys,
                state.scale,
                state.light,
                state.accent,
            );
            state.repaint_all();
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let raw_args: Vec<String> = env::args().skip(1).collect();

    if raw_args.first().map(String::as_str) == Some("--help")
        || raw_args.first().map(String::as_str) == Some("-h")
    {
        println!("{HELP_TEXT}");
        return;
    }
    if raw_args.first().map(String::as_str) == Some("--version")
        || raw_args.first().map(String::as_str) == Some("-V")
    {
        println!("{APP} {VERSION}");
        return;
    }

    let sock = ipc::socket_path(APP, false);
    let cfg = store::settings_path();
    let keys = store::key_table();

    // Normalize `--status --json` -> `--status` (status is always JSON)
    let norm_args: Vec<String> = if raw_args.len() == 2
        && raw_args[0] == "--status"
        && raw_args[1] == "--json"
    {
        vec!["--status".to_string()]
    } else {
        raw_args.clone()
    };

    // Standard CLI hooks: --status / --get / --set / --keys / --do
    if let Some(first) = norm_args.first().map(String::as_str) {
        if cli::HOOKS.contains(&first) {
            if matches!(first, "--set" | "--do") {
                if let Some(why) = store::gate_reason() {
                    eprintln!("{APP}: {why}");
                    std::process::exit(cli::REFUSED);
                }
            }
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            if let Some(code) = cli::run_hooks(
                &norm_args,
                APP,
                &keys,
                Some(&sock),
                &cfg,
                true,
                stopped_status,
                || ipc::lock_pid(APP),
                &mut stdout,
                &mut stderr,
            ) {
                std::process::exit(code);
            }
        }
    }

    // --list --json (read-only; allowed under automation gate)
    if norm_args.iter().any(|a| a == "--list") {
        if !norm_args.iter().any(|a| a == "--json") {
            eprintln!("{APP}: --list needs --json (the only output form)");
            std::process::exit(cli::USAGE);
        }
        match ipc::ask(&sock, "LISTJSON", Duration::from_secs(5)) {
            AskResult::Reply(r) if r.starts_with("OK ") => {
                println!("{}", &r[3..]);
            }
            _ => {
                let (notes, bad) = store::load_all();
                println!("{}", store::listing_json(&notes, &bad));
            }
        }
        return;
    }

    // --quit
    if norm_args.first().map(String::as_str) == Some("--quit") {
        if let Some(why) = store::gate_reason() {
            eprintln!("{APP}: {why}");
            std::process::exit(cli::REFUSED);
        }
        let pid = ipc::lock_pid(APP);
        let reply = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        let was_running = matches!(reply, AskResult::Reply(_)) || pid.is_some();
        // A refused request ("ERR …", e.g. the peer gate) is final: report why at once instead
        // of waiting 8 s for an exit that will never come.
        let refusal = quit_refusal(&reply);
        if let Some(why) = refusal {
            eprintln!("{APP}: {why}");
        }
        let mut gone = !matches!(reply, AskResult::Reply(_));
        let end = if refusal.is_some() {
            Instant::now()
        } else {
            Instant::now() + Duration::from_secs(8)
        };
        while !gone && Instant::now() < end {
            if ipc::lock_pid(APP).is_none() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        println!(
            "{}",
            json!({
                "was_running": was_running,
                "pid": pid,
                "stopped": gone,
            })
        );
        std::process::exit(if gone { cli::OK } else { cli::REFUSED });
    }

    // Parse GUI flags
    let mut mode = LaunchMode::Show;
    let mut standalone = false;
    let mut colour_override: Option<String> = None;
    let mut theme_override: Option<String> = None;
    let mut shot_note: Option<PathBuf> = None;
    let mut shot_list: Option<PathBuf> = None;

    let mut i = 0;
    while i < norm_args.len() {
        match norm_args[i].as_str() {
            "--standalone" => standalone = true,
            "--notes" => mode = LaunchMode::NotesList,
            "--restore" => mode = LaunchMode::Restore,
            "--new" => {
                let mut rest = Vec::new();
                while i + 1 < norm_args.len() && !norm_args[i + 1].starts_with("--") {
                    i += 1;
                    rest.push(norm_args[i].clone());
                }
                mode = LaunchMode::New(rest.join(" "));
            }
            "--colour" | "--color" if i + 1 < norm_args.len() => {
                i += 1;
                colour_override = Some(norm_args[i].clone());
            }
            "--theme" if i + 1 < norm_args.len() => {
                i += 1;
                theme_override = Some(norm_args[i].clone());
            }
            "--shot" if i + 1 < norm_args.len() => {
                i += 1;
                shot_note = Some(PathBuf::from(&norm_args[i]));
            }
            "--shot-list" if i + 1 < norm_args.len() => {
                i += 1;
                shot_list = Some(PathBuf::from(&norm_args[i]));
            }
            other => {
                eprintln!("{APP}: unknown argument {other} (see --help)");
                std::process::exit(cli::USAGE);
            }
        }
        i += 1;
    }

    if let Some(why) = store::gate_reason() {
        eprintln!("{APP}: {why}");
        std::process::exit(cli::REFUSED);
    }

    // Fast-path --restore: exit 0 immediately without opening X11 if restore=false or 0 open notes
    if mode == LaunchMode::Restore && !standalone {
        let cmd = "RESTORE";
        if let AskResult::Reply(r) = ipc::ask(&sock, cmd, Duration::from_secs(5)) {
            std::process::exit(if r.starts_with("OK") { 0 } else { 1 });
        }
        let st = StickySettings::load();
        if !st.restore {
            std::process::exit(0);
        }
        let (notes, _) = store::load_all();
        if !notes.iter().any(|d| d.open && d.deleted.is_none()) {
            std::process::exit(0);
        }
    }

    let _ = theme::status_fields(ThemeTarget::Apps);
    let opts = LaunchOpts {
        mode,
        standalone,
        colour_override,
        theme_override,
        shot_note,
        shot_list,
    };
    std::process::exit(run_gui(opts));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::NoteDoc;
    use crate::store::{NoteRecord, COLOURS};
    use crate::theme_look::{list_palette, note_strip_body, swatch_edge, Rgb};

    fn rel_lum(c: Rgb) -> f64 {
        let f = |v: u8| {
            let x = (v as f64) / 255.0;
            if x <= 0.03928 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f(c.0) + 0.7152 * f(c.1) + 0.0722 * f(c.2)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let la = rel_lum(a);
        let lb = rel_lum(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn test_swatch_edge_contrast_all_six_colours() {
        for light in [false, true] {
            let pal = list_palette(light, (0, 120, 215));
            for &col in COLOURS {
                let edge = swatch_edge(col, light);
                let (strip, _) = note_strip_body(col, light);
                let c_card = contrast(edge, pal.card).max(contrast(strip, pal.card));
                assert!(
                    c_card >= 3.0,
                    "swatch {col} light={light} contrast on card too low: {c_card:.2}"
                );
            }
        }
    }

    #[test]
    fn test_doc_edit_undo_redo_and_formatting() {
        let mut d = NoteDoc::new();
        d.insert_plain_text("Shopping\nmilk");
        assert_eq!(d.to_plain_text(), "Shopping\nmilk");

        // Select "Shopping" and toggle bold/italic/underline/strike
        d.anchor = 0;
        d.caret = 8;
        for k in ["bold", "italic", "underline", "strike"] {
            assert!(d.toggle_format(k));
        }
        let html = d.to_html();
        assert!(html.contains("font-weight:700"));
        assert!(html.contains("font-style:italic"));
        assert!(html.contains("underline"));
        assert!(html.contains("line-through"));
        assert!(!html.contains("font-size:"));

        // Roundtrip HTML -> NoteDoc
        let d2 = NoteDoc::from_html_or_text(&html, "");
        assert_eq!(d2.to_plain_text(), "Shopping\nmilk");
        assert!(d2.paras[0].chars[0].fmt.bold);
        assert!(d2.paras[0].chars[0].fmt.italic);
        assert!(d2.paras[0].chars[0].fmt.underline);
        assert!(d2.paras[0].chars[0].fmt.strike);
        assert!(!d2.paras[1].chars[0].fmt.bold);

        // Toggle bullets on second line
        d.move_caret(d.total_len(), false);
        d.toggle_format("bullets");
        assert!(d.current_bullet());
        assert!(d.to_html().contains("<li>"));

        // Undo bullet
        assert!(d.undo());
        assert!(!d.current_bullet());
        assert!(d.redo());
        assert!(d.current_bullet());
    }

    #[test]
    fn test_html_sanitization_drops_foreign_styles() {
        let mut d = NoteDoc::new();
        d.insert_sanitized_html("<b style='color:red;font-size:40px'>Rich</b> <i>it</i>");
        assert_eq!(d.to_plain_text(), "Rich it");
        let h = d.to_html();
        assert!(h.contains("font-weight:700"));
        assert!(h.contains("font-style:italic"));
        assert!(!h.contains("color:"));
        assert!(!h.contains("40px"));
    }

    #[test]
    fn test_ukrainian_keysym_decoding() {
        assert_eq!(x11_util::keysym_to_char(0x06a4), Some('є'));
        assert_eq!(x11_util::keysym_to_char(0x06a6), Some('і'));
        assert_eq!(x11_util::keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(x11_util::keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(x11_util::keysym_to_char(0x06b4), Some('Є'));
        assert_eq!(x11_util::keysym_to_char(0x06b6), Some('І'));
        assert_eq!(x11_util::keysym_to_char(0x06b7), Some('Ї'));
        assert_eq!(x11_util::keysym_to_char(0x06bd), Some('Ґ'));
    }

    #[test]
    fn test_note_record_schema_roundtrip() {
        let mut rec = NoteRecord::new("Київ\nє і ї ґ", Some("blue"), Some([120, 240, 600, 560]), Some(1800000000.0));
        rec.on_top = true;
        let val = rec.to_value();
        let back = NoteRecord::from_value(&val).expect("roundtrip");
        assert_eq!(back.id, rec.id);
        assert_eq!(back.text, "Київ\nє і ї ґ");
        assert_eq!(back.colour, "blue");
        assert_eq!(back.geometry, Some([120, 240, 600, 560]));
        assert!(back.on_top);
        assert_eq!(back.title(60), "Київ");
        assert!(back.matches("київ ї"));
        assert!(!back.matches("missing"));
    }

    #[test]
    fn test_modern_c6_titanium_neon_palettes() {
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        let dark_list = crate::theme_look::list_palette_with_tokens(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff"),
        );
        assert_eq!(dark_list.window, (0x06, 0x07, 0x09));
        assert_eq!(dark_list.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark_list.tok.r_card, 12);
        assert_eq!(dark_list.tok.r_input, 10);
        assert_eq!(dark_list.tok.r_pill, 999);

        let light_list = crate::theme_look::list_palette_with_tokens(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
        );
        assert_eq!(light_list.window, (0xf5, 0xf6, 0xf9));
        assert_eq!(light_list.card, (0xff, 0xff, 0xff));

        for light in [false, true] {
            for &col in COLOURS {
                let np = crate::theme_look::note_palette(col, light, (56, 152, 255));
                assert!(
                    contrast(np.text, np.body) >= 7.0,
                    "note {col} light={light} text contrast on body too low"
                );
            }
        }
    }

    // --- 2026-12-03 manual QA regressions ---

    #[test]
    fn qa_selection_copy_keeps_formatting_and_pastes_back_rich() {
        let mut doc = NoteDoc::new();
        doc.toggle_format("underline");
        doc.insert_plain_text("Hello");
        doc.toggle_format("underline");
        doc.insert_plain_text(" world\nПривіт");
        // Select "Hello world\nПри" (flat 0..15).
        doc.anchor = 0;
        doc.caret = 15;
        let html = doc.selected_html().expect("selection gives HTML");
        assert!(html.contains("underline"), "{html}");
        assert!(html.contains("Hello") && html.contains("При") && !html.contains("Привіт"));
        assert_eq!(doc.selected_text(), "Hello world\nПри");

        let mut dst = NoteDoc::new();
        dst.insert_sanitized_html(&html);
        assert_eq!(dst.to_plain_text(), "Hello world\nПри");
        assert!(dst.paras[0].chars[0].fmt.underline, "underline survives the paste");
        assert!(!dst.paras[0].chars[6].fmt.underline);

        doc.anchor = doc.caret;
        assert!(doc.selected_html().is_none(), "no selection -> no HTML");
    }

    #[test]
    fn qa_selection_html_keeps_bullets() {
        let mut doc = NoteDoc::from_plain("one\ntwo");
        doc.anchor = 0;
        doc.caret = 7;
        doc.toggle_format("bullets");
        let html = doc.selected_html().unwrap();
        assert!(html.contains("<li>"), "{html}");
    }

    #[test]
    fn qa_header_press_waits_for_drag_threshold_before_wm_move() {
        use crate::note_win::{drag_threshold_passed, WM_DRAG_THRESHOLD};
        let t = WM_DRAG_THRESHOLD * 2; // 200 %
        // A click / touchpad tap (no travel) never hands the pointer to the WM.
        assert!(!drag_threshold_passed((100, 100), (100, 100), t));
        assert!(!drag_threshold_passed((100, 100), (100 + t, 100 - t), t));
        assert!(drag_threshold_passed((100, 100), (100 + t + 1, 100), t));
        assert!(drag_threshold_passed((100, 100), (100, 100 - t - 1), t));
    }

    #[test]
    fn qa_pointer_inside_window_bounds() {
        use crate::note_win::pointer_inside;
        assert!(pointer_inside(true, 0, 0, 600, 560));
        assert!(pointer_inside(true, 599, 559, 600, 560));
        assert!(!pointer_inside(true, 600, 10, 600, 560));
        assert!(!pointer_inside(true, -1, 10, 600, 560));
        assert!(!pointer_inside(false, 10, 10, 600, 560));
    }

    #[test]
    fn qa_confirm_and_about_dialogs_are_fixed_size() {
        let fixed = crate::x11_util::size_hints_words(10, 20, 864, 360, 864, 360, Some((864, 360)));
        assert_eq!(fixed[0] & 32, 32, "PMaxSize set");
        assert_eq!((fixed[5], fixed[6], fixed[7], fixed[8]), (864, 360, 864, 360));
        let note = crate::x11_util::size_hints_words(10, 20, 600, 560, 320, 240, None);
        assert_eq!(note[0], 1 | 4 | 16 | 512, "notes stay resizable");
        assert_eq!((note[7], note[8]), (0, 0));
    }

    #[test]
    fn qa_search_box_ctrl_a_selects_and_clears() {
        use crate::list_win::{search_backspace, search_insert, search_select_all};
        let mut q = String::from("хліб");
        let mut sel = false;
        assert!(search_select_all(&q, &mut sel) && sel);
        assert!(search_backspace(&mut q, &mut sel));
        assert!(q.is_empty() && !sel);

        q.push_str("молоко");
        search_select_all(&q, &mut sel);
        search_insert(&mut q, &mut sel, 'H');
        assert_eq!(q, "H");
        assert!(!sel);
        search_insert(&mut q, &mut sel, 'i');
        assert_eq!(q, "Hi");
        assert!(search_backspace(&mut q, &mut sel));
        assert_eq!(q, "H", "plain BackSpace still deletes one character");

        let mut empty = String::new();
        assert!(!search_select_all(&empty, &mut sel) && !sel, "nothing to select");
        assert!(!search_backspace(&mut empty, &mut sel));
    }

    // ---- Wave 2 diamond pass ------------------------------------------------------------

    #[test]
    fn w2_poll_timeout_sleeps_forever_when_idle_and_rounds_up() {
        let now = Instant::now();
        assert_eq!(poll_timeout_ms(None, now), -1, "idle: no wakeups at all");
        assert_eq!(poll_timeout_ms(Some(now), now), 0);
        assert_eq!(poll_timeout_ms(now.checked_sub(Duration::from_secs(1)), now), 0, "overdue");
        assert_eq!(poll_timeout_ms(Some(now + Duration::from_micros(10_200)), now), 11);
        assert_eq!(poll_timeout_ms(Some(now + Duration::from_micros(1)), now), 1, "never spins at 0");
        assert_eq!(
            poll_timeout_ms(Some(now + Duration::from_secs(u32::MAX as u64)), now),
            i32::MAX,
            "huge deadlines saturate"
        );
    }

    #[test]
    fn w2_text_keys_follow_group_altgr_caps_and_stay_ukrainian() {
        use nfua_common_rs::xkb::{CoreKeymap, DEFAULT_LEVEL3_MASK};
        use x11rb::protocol::xproto::KeyButMask;
        // keycode 10: a A ф Ф | (no group-1 level 3) | AltGr level 3/4 of group 2: ґ Ґ
        // keycode 11: Return (a control keysym), keycode 12: keysym 0x06d9, a legacy letter outside the Ukrainian alphabet.
        let map = CoreKeymap::from_parts(
            10,
            6,
            vec![
                0x0061, 0x0041, 0x06c6, 0x06e6, 0x06ad, 0x06bd, //
                0xff0d, 0, 0, 0, 0, 0, //
                0x06d9, 0x06f9, 0, 0, 0, 0,
            ],
        );
        let keys = x11_util::TextKeys::from_parts(map, DEFAULT_LEVEL3_MASK);
        let g2 = KeyButMask::from(1u16 << 13);
        assert_eq!(keys.char_for(10, KeyButMask::default()), Some('a'));
        assert_eq!(keys.char_for(10, KeyButMask::SHIFT), Some('A'));
        assert_eq!(keys.char_for(10, g2), Some('ф'));
        assert_eq!(keys.char_for(10, g2 | KeyButMask::LOCK), Some('Ф'), "Caps Lock");
        assert_eq!(keys.char_for(10, g2 | KeyButMask::MOD5), Some('ґ'), "AltGr");
        assert_eq!(keys.char_for(10, g2 | KeyButMask::MOD5 | KeyButMask::SHIFT), Some('Ґ'));
        assert_eq!(keys.char_for(11, KeyButMask::default()), None, "Return is not text");
        assert_eq!(keys.char_for(12, KeyButMask::default()), None, "only letters of the Ukrainian alphabet");
        assert_eq!(keys.char_for(9, KeyButMask::default()), None, "below min keycode");
        assert_eq!(keys.char_for(200, KeyButMask::default()), None, "past the table");
        let empty = x11_util::TextKeys::default();
        assert_eq!(empty.char_for(10, KeyButMask::default()), None, "no keymap: no panic");
    }

    #[test]
    fn w2_html_entities_reject_control_chars_and_stay_linear() {
        let doc = NoteDoc::from_html_or_text("<p>a&#0;b&#x7;c&#65;&#x42;&amp;</p>", "");
        assert_eq!(doc.to_plain_text(), "a&#0;b&#x7;cAB&");
        // A huge run of bare `&` (no `;` anywhere) must decode quickly and unchanged.
        let amps = "&".repeat(200_000);
        let started = Instant::now();
        let doc = NoteDoc::from_html_or_text(&format!("<p>{amps}</p>"), "");
        assert_eq!(doc.to_plain_text().len(), amps.len());
        assert!(started.elapsed() < Duration::from_secs(5), "quadratic entity scan");
        // Multi-byte text around entities keeps char boundaries intact.
        let doc = NoteDoc::from_html_or_text("<p>Привіт &lt;ґ&gt; &unknown; &</p>", "");
        assert_eq!(doc.to_plain_text(), "Привіт <ґ> &unknown; &");
        // Truncated / malformed markup never panics.
        for bad in ["<", "<p", "<b><i><u>x", "</p></p></b>", "&#", "&#x;", "&#99999999999;", "<p>&"] {
            let _ = NoteDoc::from_html_or_text(bad, "fallback");
        }
    }

    #[test]
    fn w2_hung_up_x_socket_stops_the_loops() {
        assert!(!x_fd_hung_up(0));
        assert!(!x_fd_hung_up(libc::POLLIN));
        assert!(x_fd_hung_up(libc::POLLHUP));
        assert!(x_fd_hung_up(libc::POLLIN | libc::POLLERR));
        assert!(x_fd_hung_up(libc::POLLNVAL));
    }

    #[test]
    fn w2_quit_refusal_reports_reason() {
        assert_eq!(quit_refusal(&AskResult::Reply("OK".into())), None);
        assert_eq!(quit_refusal(&AskResult::NoServer), None);
        assert_eq!(quit_refusal(&AskResult::NoReply), None);
        assert_eq!(
            quit_refusal(&AskResult::Reply("ERR refused: agent session".into())),
            Some("refused: agent session")
        );
        assert_eq!(quit_refusal(&AskResult::Reply("ERR".into())), Some("refused"));
    }

    #[test]
    fn test_i18n_uk_sticky_labels_and_tray_menu() {
        let _ = i18n::set_active_locale("uk");
        assert_eq!(store::colour_display_name("yellow"), "Жовтий");
        assert_eq!(store::colour_display_name("blue"), "Синій");
        let (_, _, children) = tray::build_dbusmenu_root();
        assert_eq!(children.len(), 5);
        assert_eq!(i18n::tr("Search notes…"), "Пошук нотаток…");
        assert_eq!(i18n::tr("Take a note…"), "Записати нотатку…");
        assert_eq!(i18n::tr("About Sticky Notes"), "Про Наліпки");
        let _ = i18n::set_active_locale("en");
    }

    #[test]
    fn w2_note_files_are_private_and_leave_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nfua-sticky-w2-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("0123456789abcdef.json");
        store::atomic_write_json(&path, &json!({"id": "0123456789abcdef"})).expect("write");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "note file must be owner-only");
        let dmode = std::fs::metadata(&dir).expect("dir meta").permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["0123456789abcdef.json".to_string()], "no temp leftovers");
        // A target that cannot be written (a directory in its place) fails cleanly.
        let blocked = dir.join("blocked.json");
        std::fs::create_dir_all(&blocked).expect("mkdir");
        assert!(store::atomic_write_json(&blocked, &json!({})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn laser44_limits_mtime_lock_gate_and_geometry_bounds() {
        let dir = std::env::temp_dir().join(format!("nfua-sticky-laser44-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let prev_data = env::var("XDG_DATA_HOME").ok();
        let prev_cfg = env::var("XDG_CONFIG_HOME").ok();
        let prev_ro = env::var("NFUA_STICKY_READONLY").ok();
        env::set_var("XDG_DATA_HOME", dir.join("data"));
        env::set_var("XDG_CONFIG_HOME", dir.join("cfg"));

        // 1. JSON geometry bounds reject non-positive / non-finite & clamp huge coordinates
        assert!(store::clamp_geometry_f64(0.0, 0.0, 0.0, 100.0).is_none());
        assert!(store::clamp_geometry_f64(f64::NAN, 0.0, 100.0, 100.0).is_none());
        let clamped = store::clamp_geometry_f64(1e9, -1e9, 1_000_000.0, 20.0).unwrap();
        assert_eq!(clamped, [32_768, -32_768, 8192, 64]);

        // 2. Cap note size (1M chars) & undo char budget
        let over = "a".repeat(store::MAX_NOTE_CHARS + 5000);
        let mut doc = NoteDoc::from_plain(&over);
        assert_eq!(doc.total_len(), store::MAX_NOTE_CHARS);
        doc.insert_char('x');
        assert_eq!(doc.total_len(), store::MAX_NOTE_CHARS);

        // Repeated edits on a 900k-char note keep undo stack bounded by MAX_UNDO_CHARS (4M)
        let big = "b".repeat(900_000);
        let mut d2 = NoteDoc::from_plain(&big);
        for _ in 0..10 {
            let len = d2.total_len();
            d2.caret = len;
            d2.anchor = len;
            d2.backspace(false);
        }
        let mut undo_count = 0usize;
        while d2.undo() {
            undo_count += 1;
        }
        assert!((1..=doc::MAX_UNDO_CHARS / 899_000 + 1).contains(&undo_count));

        // Paste size capped at 4 MiB even with multi-byte UTF-8
        let huge_paste = "ї".repeat(store::MAX_PASTE_BYTES / 2 + 10_000);
        let mut d3 = NoteDoc::new();
        d3.insert_plain_text(&huge_paste);
        assert!(d3.total_len() <= store::MAX_NOTE_CHARS);

        // 3. Automation / readonly gate blocks even bypassed attempts unless unset
        env::set_var("NFUA_STICKY_READONLY", "1");
        assert!(store::gate_reason().is_some());
        let mut rec = NoteRecord::new("hi", Some("yellow"), None, None);
        assert!(store::save_note(&mut rec, false).is_err());
        env::remove_var("NFUA_STICKY_READONLY");

        // 4. Concurrent external modification detected via mtime + inode check on save
        let mut rec_a = NoteRecord::new("v1", Some("yellow"), None, None);
        store::save_note(&mut rec_a, true).unwrap();
        let mut rec_b = store::load_note(&rec_a.id).expect("load_note");
        rec_b.text = "v2".into();
        std::thread::sleep(Duration::from_millis(15));
        store::save_note(&mut rec_b, true).unwrap();
        rec_a.text = "stale".into();
        assert!(store::save_note(&mut rec_a, true).is_err());

        match prev_ro { Some(v) => env::set_var("NFUA_STICKY_READONLY", v), None => env::remove_var("NFUA_STICKY_READONLY") }
        match prev_data { Some(v) => env::set_var("XDG_DATA_HOME", v), None => env::remove_var("XDG_DATA_HOME") }
        match prev_cfg { Some(v) => env::set_var("XDG_CONFIG_HOME", v), None => env::remove_var("XDG_CONFIG_HOME") }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
