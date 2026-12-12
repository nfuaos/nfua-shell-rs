//! `nfua-notepad-rs`: 1:1 pixel-perfect native Rust Notepad for NFUA OS.
//!
//! Classic single-document Notepad matching `nfua-notepad` at 100%-200%+ HiDPI:
//! - Exact Menu Bar (`File`, `Edit`, `Format`, `View`, `Help`) with native themed dropdowns
//! - Exact Status Bar (`Ln X, Col Y | 100% | LF | UTF-8`, clickable cells)
//! - Rich system Font Picker (`Format -> Font...`) with family search, Regular/Italic/Bold/Bold Italic,
//!   custom sizes, and live FreeType sample preview
//! - Native modal Unsaved Changes confirmation (`Save` / `Don't Save` / `Cancel`) on close/new/open
//! - `Search the web...` (`Ctrl+E`) in `Edit` menu and editor right-click menu
//! - Complete `Help` menu (`View Help`, `Keyboard Shortcuts`, `About Notepad`)
//! - Native HiDPI themed Xcursor loading via `libXcursor.so.1` + XRender (zero tiny legacy cursors)
//! - Zero-ghost-blink startup via ICCCM `WM_NORMAL_HINTS` + exact `_NET_FRAME_EXTENTS` geometry persistence.

mod dialogs;
mod doc;
mod fonts;
mod linelayout;
mod markdown;
mod menus;
mod session;
mod settings;
mod syntax;
mod ui;
mod x11_util;

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuOutcome,
};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing};
use nfua_common_rs::x11::{workarea, Rect as ScreenRect};
use nfua_common_rs::xdnd::XdndTarget;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ButtonPressEvent, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity, KeyButMask,
    PropMode, Window, WindowClass, BUTTON_PRESS_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::dialogs::{
    show_about_dialog, show_font_dialog, show_help_dialog, show_page_setup_dialog,
    show_print_dialog, show_unsaved_dialog, DialogCtx, UnsavedChoice,
};
use crate::doc::{current_time_date, Document, Encoding, Eol, Pos, TypingKind, MAX_DOC_BYTES};
use crate::fonts::EditorFont;
use crate::menus::{
    build_editor_context_menu, build_encoding_menu, build_status_cell_menu, build_top_menu,
    TOP_MENUS,
};
use crate::settings::{register_pid, try_cli, unregister_pid, CodeModePref, NotepadSettings};
use crate::ui::{
    ensure_caret_visible, hit_test_editor, pos_to_xy, refresh_layout, render_frame, visual_row_of,
    BarBtn, BarMode, FrameLayout, HoverTarget, InputFocus, UiState,
};
use crate::x11_util::{
    build_google_search_url, claim_clipboard, clamp_window_rect, clipboard_has_owner,
    decode_keypress_char, handle_selection_request, is_maximized, launch_google_search,
    outer_window_origin, read_clipboard, set_window_title, set_wm_class, set_wm_normal_hints,
    CursorSet, X11Atoms,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_INSERT: u32 = 0xff63;
const XK_F1: u32 = 0xffbe;
const XK_F3: u32 = 0xffc0;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_ADD: u32 = 0xffab;
const XK_KP_SUBTRACT: u32 = 0xffad;

static STOP: AtomicBool = AtomicBool::new(false);
static RELOAD_SETTINGS: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// True once SIGTERM / SIGINT / SIGHUP arrived: every modal loop closes and the main loop saves
/// unsaved text and exits.
pub(crate) fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Block until `xfd` / `tfd` (if `>= 0`) is readable, a stop / reload signal arrives, or
/// `deadline` passes (`None` = no timeout). The stop signals are blocked between the flag check
/// and `ppoll`, which unblocks them atomically, so a signal that lands right before the sleep
/// still wakes it (a plain `poll` with no timeout could miss it and never wake up).
pub(crate) fn sleep_until_ready(xfd: i32, tfd: i32, deadline: Option<Duration>, wake_on_reload: bool) {
    sleep_until_ready_with(xfd, tfd, -1, deadline, wake_on_reload);
}

/// [`sleep_until_ready`] that also wakes on `wfd` (the theme/fonts inotify fd; `-1` = none).
/// Negative fds are ignored by `ppoll`.
pub(crate) fn sleep_until_ready_with(
    xfd: i32,
    tfd: i32,
    wfd: i32,
    deadline: Option<Duration>,
    wake_on_reload: bool,
) {
    let mut pfds = [
        libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: tfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: wfd, events: libc::POLLIN, revents: 0 },
    ];
    let nfds = pfds.len() as libc::nfds_t;
    // Round up so a sub-millisecond remainder does not spin with a zero timeout.
    let ts = deadline.map(|d| {
        let d = d + Duration::from_micros(500);
        libc::timespec {
            tv_sec: d.as_secs().min(i32::MAX as u64) as libc::time_t,
            tv_nsec: libc::c_long::from(d.subsec_nanos() as i32),
        }
    });
    unsafe {
        let mut block: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut block);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGUSR1] {
            libc::sigaddset(&mut block, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut old);
        // Modal dialogs leave a pending reload to the main loop (`wake_on_reload == false`),
        // otherwise its flag would keep them from sleeping at all.
        let reload = wake_on_reload && RELOAD_SETTINGS.load(Ordering::SeqCst);
        if !STOP.load(Ordering::SeqCst) && !reload {
            let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
            libc::ppoll(pfds.as_mut_ptr(), nfds, tsp, &old);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
    }
}

/// Sets the flag when dropped, so the watcher below also ends if the menu code panics.
struct MenuDone<'a>(&'a AtomicBool, std::thread::Thread);

impl Drop for MenuDone<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        self.1.unpark();
    }
}

/// Run a blocking shared-library menu, and close it as soon as `stop` is set.
///
/// The menu loop does not know about our stop flag, but it closes on a click outside the menu.
/// While it runs, a small watcher thread sends this client (and nobody else) such a click.
fn with_stoppable_menu<R>(
    conn: &RustConnection,
    win: Window,
    stop: &AtomicBool,
    menu: impl FnOnce() -> R,
) -> R {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if stop.load(Ordering::SeqCst) {
                    let _ = conn.send_event(false, win, EventMask::NO_EVENT, outside_click(win));
                    let _ = conn.flush();
                }
                std::thread::park_timeout(Duration::from_millis(40));
            }
        });
        let _done = MenuDone(&done, watcher.thread().clone());
        menu()
    })
}

/// Button press far outside every window. Button 0 does not exist, so the main window ignores
/// it if the menu has already closed.
fn outside_click(win: Window) -> ButtonPressEvent {
    ButtonPressEvent {
        response_type: BUTTON_PRESS_EVENT,
        detail: 0,
        sequence: 0,
        time: x11rb::CURRENT_TIME,
        root: x11rb::NONE,
        event: win,
        child: x11rb::NONE,
        root_x: i16::MIN,
        root_y: i16::MIN,
        event_x: i16::MIN,
        event_y: i16::MIN,
        state: KeyButMask::default(),
        same_screen: true,
    }
}

extern "C" fn on_usr1(_: libc::c_int) {
    RELOAD_SETTINGS.store(true, Ordering::SeqCst);
}

/// Lower-case Latin-1 character for a Ctrl / mnemonic shortcut keysym, or
/// `'\0'` for every other keysym. A plain `ks as u8 as char` truncates
/// function keysyms (`Home` 0xff50 -> 'P', `Left` 0xff51 -> 'Q', `Right`
/// 0xff53 -> 'S', `Page_Down` 0xff56 -> 'V'), so Ctrl+Home printed, Ctrl+Left
/// quit, Ctrl+Right saved and Ctrl+Page Down pasted.
pub(crate) fn shortcut_char(ks: u32) -> char {
    if ks < 0x100 {
        (ks as u8 as char).to_ascii_lowercase()
    } else {
        '\0'
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    None,
    CharSelect,
    WordSelect(Pos, Pos),
    LineSelect(usize),
    VScroll { grab_offset: i32 },
    HScroll { grab_offset: i32 },
    PreviewScroll { grab_offset: i32 },
}

fn sync_doc_mode_on_load(
    doc: &Document,
    st: &NotepadSettings,
    ui: &mut UiState,
    preserve_existing_notice: bool,
) {
    ui.md_preview = false;
    ui.preview_scroll_px = 0;
    ui.code_mode = st.initial_code_mode(doc.is_explicit_code_file());
    if !ui.code_mode && doc.is_explicit_code_file() {
        if !preserve_existing_notice || ui.status_notice.is_none() {
            ui.status_notice = Some(format!(
                "{} detected — click Code or Ctrl+Shift+M for syntax highlighting",
                doc.detected_lang_name()
            ));
        }
    } else if !preserve_existing_notice {
        ui.status_notice = None;
    }
}

fn set_code_mode(enabled: bool, st: &mut NotepadSettings, ui: &mut UiState, standalone: bool) {
    ui.code_mode = enabled;
    st.super_mode = enabled;
    st.code_mode = if enabled {
        CodeModePref::Code
    } else {
        CodeModePref::Plain
    };
    if !enabled {
        ui.md_preview = false;
        ui.preview_scroll_px = 0;
    }
    if !standalone {
        let mut m = Map::new();
        m.insert(
            "code_mode".into(),
            Value::String(st.code_mode.as_str().to_string()),
        );
        m.insert("super".into(), Value::Bool(enabled));
        st.save_changes(m);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingDestructive {
    None,
    Exit,
    New,
    Open,
}

struct LaunchOpts {
    files: Vec<String>,
    standalone: bool,
    theme_override: Option<String>,
    shot: Option<PathBuf>,
    shot_dialog: Option<String>,
    shot_find: Option<String>,
    shot_select: Option<(Pos, Pos)>,
    test_sock: Option<PathBuf>,
}

fn parse_select_spec(s: &str) -> Option<(Pos, Pos)> {
    let (a, b) = s.split_once('-')?;
    let parse_p = |part: &str| -> Option<Pos> {
        let (l, c) = part.split_once(':')?;
        Some(Pos::new(l.parse().ok()?, c.parse().ok()?))
    };
    Some((parse_p(a)?, parse_p(b)?))
}

fn parse_launch_opts(args: &[String]) -> LaunchOpts {
    let mut opts = LaunchOpts {
        files: Vec::new(),
        standalone: false,
        theme_override: None,
        shot: None,
        shot_dialog: None,
        shot_find: None,
        shot_select: None,
        test_sock: env::var("NFUA_NOTEPAD_TEST_SOCK").ok().map(PathBuf::from),
    };
    let mut i = 0usize;
    let mut positional_only = false;
    while i < args.len() {
        let a = args[i].as_str();
        if positional_only {
            opts.files.push(args[i].clone());
            i += 1;
            continue;
        }
        match a {
            "--" => positional_only = true,
            "--standalone" => opts.standalone = true,
            "--theme" if i + 1 < args.len() => {
                opts.theme_override = Some(args[i + 1].to_ascii_lowercase());
                i += 1;
            }
            "--shot" if i + 1 < args.len() => {
                opts.shot = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--shot-dialog" if i + 1 < args.len() => {
                opts.shot_dialog = Some(args[i + 1].to_ascii_lowercase());
                i += 1;
            }
            "--find" if i + 1 < args.len() => {
                opts.shot_find = Some(args[i + 1].clone());
                i += 1;
            }
            "--select" if i + 1 < args.len() => {
                opts.shot_select = parse_select_spec(&args[i + 1]);
                i += 1;
            }
            "--test-sock" if i + 1 < args.len() => {
                opts.test_sock = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "-" => opts.files.push("-".to_string()),
            _ if !a.starts_with('-') => opts.files.push(args[i].clone()),
            _ => {}
        }
        i += 1;
    }
    opts
}

fn window_root_origin(conn: &RustConnection, win: Window, root: Window) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

enum ExternalFileChoice {
    Picked(PathBuf),
    Cancelled,
    Unavailable,
}

/// Keep the parent window alive while a blocking external helper (the file
/// chooser) runs: repaint it from its last frame on Expose and answer
/// clipboard requests (pasting text copied in Notepad into the chooser's name
/// field). Input events are dropped, so the window stays modal.
fn pump_parent_expose(
    conn: &RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &ShmSurface,
    atoms: &X11Atoms,
    own_clip: &str,
) {
    let mut exposed = false;
    while let Ok(Some(ev)) = conn.poll_for_event() {
        match ev {
            Event::Expose(e) if e.window == win && e.count == 0 => exposed = true,
            Event::SelectionRequest(req) => {
                handle_selection_request(conn, atoms, &req, own_clip);
            }
            _ => {}
        }
    }
    if exposed {
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    }
}

/// Run `cmd` to completion and return its stdout, calling `pump` every few
/// milliseconds meanwhile so the caller's window keeps repainting (a plain
/// `Command::output()` stalled the whole event loop: no repaint, no clipboard
/// or test-socket replies until the dialog closed).
/// `None` = the program could not be started.
fn run_pumping(mut cmd: Command, pump: &mut dyn FnMut()) -> Option<(bool, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                pump();
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    Some((ok, reader.join().unwrap_or_default()))
}

fn try_external_file_dialog(
    save: bool,
    start_dir: &str,
    default_name: &str,
    pump: &mut dyn FnMut(),
) -> ExternalFileChoice {
    if env::var("NFUA_NOTEPAD_NO_PORTAL").as_deref() == Ok("1") {
        return ExternalFileChoice::Unavailable;
    }
    let mut cmd = Command::new("zenity");
    cmd.arg("--file-selection");
    if save {
        cmd.arg("--save").arg("--confirm-overwrite");
        cmd.arg(format!("--title={}", i18n::tr("Save As")));
    } else {
        cmd.arg(format!("--title={}", i18n::tr("Open")));
    }
    if !start_dir.is_empty() {
        let mut p = PathBuf::from(start_dir);
        if save && !default_name.is_empty() {
            p.push(default_name);
        }
        cmd.arg(format!("--filename={}", p.display()));
    }
    let Some((ok, out)) = run_pumping(cmd, pump) else {
        return ExternalFileChoice::Unavailable;
    };
    if !ok {
        return ExternalFileChoice::Cancelled;
    }
    let s = out.trim().to_string();
    if s.is_empty() {
        ExternalFileChoice::Cancelled
    } else {
        ExternalFileChoice::Picked(PathBuf::from(s))
    }
}

fn begin_open_flow(
    doc: &mut Document,
    st: &mut NotepadSettings,
    ui: &mut UiState,
    pump: &mut dyn FnMut(),
) {
    let start_dir = doc
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| st.last_dir.clone());
    match try_external_file_dialog(false, &start_dir, "", pump) {
        ExternalFileChoice::Picked(chosen) => match Document::load_file(&chosen, st.new_eol) {
            Ok(d) => {
                if let Some(par) = chosen.parent() {
                    st.last_dir = par.to_string_lossy().into_owned();
                }
                *doc = d;
                ui.scroll_row = 0;
                ui.scroll_x = 0;
                ui.focus = InputFocus::Editor;
                sync_doc_mode_on_load(doc, st, ui, false);
            }
            Err(e) => ui.status_notice = Some(e),
        },
        ExternalFileChoice::Cancelled => {}
        ExternalFileChoice::Unavailable => {
            ui.bar_mode = BarMode::OpenPath;
            ui.path_input = doc
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(start_dir);
            ui.focus = InputFocus::BarPrimary;
        }
    }
}

fn finish_destructive(
    action: PendingDestructive,
    doc: &mut Document,
    st: &mut NotepadSettings,
    ui: &mut UiState,
    running: &mut bool,
    pump: &mut dyn FnMut(),
) {
    match action {
        PendingDestructive::None => {}
        PendingDestructive::Exit => {
            *running = false;
        }
        PendingDestructive::New => {
            *doc = Document::new_empty(st.new_eol);
            ui.scroll_row = 0;
            ui.scroll_x = 0;
            ui.bar_mode = BarMode::None;
            ui.focus = InputFocus::Editor;
            sync_doc_mode_on_load(doc, st, ui, false);
        }
        PendingDestructive::Open => {
            begin_open_flow(doc, st, ui, pump);
        }
    }
}

/// Accent RGB of a shell theme snapshot (default blue when unparsable).
fn theme_accent_rgb(th: &theme::ThemeSnapshot) -> (u8, u8, u8) {
    theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215))
}

/// Re-resolve dark mode + accent after `theme.json` changed; true when a repaint is needed.
pub(crate) fn apply_live_theme(
    st: &NotepadSettings,
    th: &theme::ThemeSnapshot,
    dark: &mut bool,
    accent: &std::cell::Cell<(u8, u8, u8)>,
) -> bool {
    let new_dark = st.dark_for(th);
    let new_accent = theme_accent_rgb(th);
    let changed = new_dark != *dark || new_accent != accent.get();
    *dark = new_dark;
    accent.set(new_accent);
    changed
}

fn run_notepad(opts: LaunchOpts) -> i32 {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_stop as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_stop as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            on_stop as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGUSR1,
            on_usr1 as *const () as usize as libc::sighandler_t,
        );
    }

    let mut st = NotepadSettings::load();
    if let Some(ref ov) = opts.theme_override {
        if matches!(ov.as_str(), "light" | "dark" | "follow") {
            st.theme = ov.clone();
        }
    }
    let mut dark = st.effective_dark();

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-notepad-rs: X11 connect failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let full_screen = ScreenRect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = workarea(&conn, root, full_screen);
    // Positions are saved in session-scale logical px (one mapping for the whole desktop); sizes
    // follow the scale of the monitor the window is on.
    let pos_scale = detect_scale_strict(Some(&conn), screen_num);
    let saved_centre = st.x.zip(st.y).map(|(x, y)| {
        let l = |v: i32| ((v as f32) * pos_scale).round() as i32;
        (l(x + st.width / 2), l(y + st.height / 2))
    });
    let scale = WindowScale::guess(&conn, screen_num, saved_centre);
    // Changes when the WM moves the window to a monitor of another scale; the closures below read it.
    let scale_cell = std::cell::Cell::new(scale);
    let pkeys = PhysicalKeys::from_connection(&conn);
    // XKB-aware client: the server then reports the active layout group (US / UA) in key
    // states, which `decode_keypress_char` needs. Without it every key typed Latin letters.
    // The XKB keymap events this selects are ignored (keysyms are read per key press).
    let _ = nfua_common_rs::xkb::enable_xkb_text_input(&conn);
    let atoms = match X11Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nfua-notepad-rs: X11 atoms failed: {e}");
            return 1;
        }
    };
    let mut cursors = CursorSet::new(&conn, screen_num, scale);

    let th = theme::current_theme();
    // Accent follows live theme.json changes (inotify below), shared with the action closures.
    let accent_cell = std::cell::Cell::new(theme_accent_rgb(&th));
    let mut text = TextEngine::new(None).expect("TextEngine init");
    let text_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    text.set_mode(text_mode);
    let mut ed_font = EditorFont::new(st.font_family.as_deref(), &st.font_style, text_mode)
        .expect("EditorFont init");
    // Live Dark/Light, accent and font smoothing: inotify on theme.json / fonts.json. The fd is
    // non-blocking and only drained after the loop woke for some other reason or for it.
    let theme_path = theme::theme_file();
    let fonts_path = theme::fonts_file();
    let locale_path = i18n::locale_file();
    let mut theme_watcher =
        FileWatcher::new(&[theme_path.clone(), fonts_path.clone(), locale_path.clone()]).ok();
    let mut icons = IconLoader::new();

    // Spawn additional windows when multiple file paths are passed on the CLI
    if opts.files.len() > 1 && opts.shot.is_none() {
        for extra in &opts.files[1..] {
            let _ = paths::spawn_reaped(paths::self_command("nfua-notepad").arg(extra));
        }
    }

    let sess_dir = session::sessions_dir();
    let mut session_id = session::new_session_id();
    let mut session_has_entry = false;
    let mut restored_notice: Option<String> = None;

    // Load initial document (first file argument, `-` stdin, orphaned session restore, or blank Untitled)
    let mut doc = if let Some(first) = opts.files.first() {
        if first == "-" {
            let mut raw = Vec::new();
            let _ = std::io::stdin()
                .take(MAX_DOC_BYTES + 1)
                .read_to_end(&mut raw);
            if raw.len() as u64 > MAX_DOC_BYTES {
                raw.truncate(MAX_DOC_BYTES as usize);
            }
            let mut d = Document::from_bytes(&raw, None, st.new_eol);
            d.mark_unsaved();
            d
        } else {
            let p = PathBuf::from(first);
            if p.exists() {
                match Document::load_file(&p, st.new_eol) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("nfua-notepad-rs: {e}");
                        Document::new_empty(st.new_eol)
                    }
                }
            } else {
                let mut d = Document::new_empty(st.new_eol);
                d.path = Some(p);
                d
            }
        }
    } else if !opts.standalone
        && opts.shot.is_none()
        && opts.test_sock.is_none()
        && st.restore_unsaved
    {
        let mut restored = None;
        if let Ok(_guard) = session::ClaimGuard::acquire(&sess_dir) {
            let mut orphans = session::find_orphans(&sess_dir);
            if let Some(first_orphan) = orphans.first_mut() {
                if let Ok(d) = first_orphan.to_document() {
                    let _ = session::claim_entry(first_orphan);
                    session_id = first_orphan.sid.clone();
                    session_has_entry = true;
                    restored_notice = Some(i18n::tr("Restored unsaved text").to_string());
                    restored = Some(d);
                }
            }
        }
        restored.unwrap_or_else(|| Document::new_empty(st.new_eol))
    } else {
        Document::new_empty(st.new_eol)
    };

    let mut ui = UiState {
        find_query: st.find_what.clone(),
        repl_query: st.find_repl.clone(),
        match_case: st.find_case,
        wrap_around: st.find_wrap,
        status_notice: restored_notice,
        ..UiState::default()
    };
    sync_doc_mode_on_load(&doc, &st, &mut ui, true);

    if let Some(ref fq) = opts.shot_find {
        ui.bar_mode = BarMode::Find;
        ui.find_query = fq.clone();
        ui.focus = InputFocus::Editor;
        if let Some((a, b)) = doc.find(fq, ui.match_case, true, true, Some(Pos::new(0, 0))) {
            doc.select(a, b);
        }
    }
    if let Some((a, b)) = opts.shot_select {
        doc.select(a, b);
    }

    // Compute exact clamped target geometry BEFORE creating/mapping window (ZERO ghost blink!)
    let raw_w = ((st.width as f32) * scale).round().max(320.0) as u32;
    let raw_h = ((st.height as f32) * scale).round().max(240.0) as u32;
    let raw_x = st
        .x
        .map(|v| ((v as f32) * pos_scale).round() as i32)
        .unwrap_or(wa.x + (wa.width - raw_w as i32) / 2);
    let raw_y = st
        .y
        .map(|v| ((v as f32) * pos_scale).round() as i32)
        .unwrap_or(wa.y + (wa.height - raw_h as i32) / 2);
    let (init_x, init_y, mut win_w, mut win_h) = clamp_window_rect(raw_x, raw_y, raw_w, raw_h, wa);
    let min_w = (320.0 * scale).round() as u32;
    let min_h = (240.0 * scale).round() as u32;

    let win = conn.generate_id().unwrap();
    let gc = conn.generate_id().unwrap();
    // Zero-flicker compositor-off hygiene: background_pixmap = NONE, bit_gravity = NORTH_WEST!
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::FOCUS_CHANGE
                | EventMask::LEAVE_WINDOW,
        );
    let _ = conn.create_window(
        depth,
        win,
        root,
        init_x as i16,
        init_y as i16,
        win_w as u16,
        win_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    );
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    // Before the first map: the WM then pushes the scale of the monitor the window is on.
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        x11rb::protocol::xproto::AtomEnum::ATOM,
        &[atoms.wm_delete_window],
    );
    set_wm_class(&conn, win, "nfua-notepad", "nfua-notepad");
    nfua_common_rs::window_icon::set_window_icon(&conn, win, "nfua-notepad");
    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref xd) = xdnd {
        let _ = xd.advertise(&conn, win);
    }
    let mut last_title = doc.window_title();
    set_window_title(&conn, win, &atoms, &last_title);
    // Set ICCCM WM_NORMAL_HINTS BEFORE map_window so XFWM4 maps directly at (init_x, init_y)
    // with NorthWestGravity and ZERO ghost blink or post-map jump!
    set_wm_normal_hints(
        &conn, win, init_x, init_y, win_w, win_h, min_w, min_h, None, true,
    );

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, win_w, win_h);
    let mut layout = render_frame(
        &mut surf,
        &mut text,
        &mut ed_font,
        &doc,
        &st,
        &ui,
        scale,
        dark,
        accent_cell.get(),
    );

    // Optional dialog proof capture (`--shot PNG --shot-dialog unsaved|font|about|help|shortcuts`)
    if let (Some(ref sp), Some(ref dlg_kind)) = (&opts.shot, &opts.shot_dialog) {
        let mut dctx = DialogCtx {
            conn: &conn,
            screen_num,
            parent_win: win,
            parent_gc: gc,
            parent_surf: &surf,
            atoms: &atoms,
            pkeys: &pkeys,
            text: &mut text,
            scale,
            dark,
            accent: accent_cell.get(),
            own_clip: "",
            test_listener: None,
        };
        match dlg_kind.as_str() {
            "unsaved" => {
                let lbl = doc
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| i18n::tr("Untitled").to_string());
                let _ = show_unsaved_dialog(&mut dctx, &lbl, Some(sp));
            }
            "font" => {
                let cur_mode = dctx.text.mode();
                let _ = show_font_dialog(
                    &mut dctx,
                    st.font_family.as_deref(),
                    &st.font_style,
                    st.font_pt,
                    cur_mode,
                    Some(sp),
                );
            }
            "about" => {
                show_about_dialog(&mut dctx, Some(sp));
            }
            "help" => {
                show_help_dialog(&mut dctx, false, Some(sp));
            }
            "shortcuts" => {
                show_help_dialog(&mut dctx, true, Some(sp));
            }
            _ => {
                let _ = surf.save_png(sp);
            }
        }
        println!(
            "{}",
            json!({
                "dialog": dlg_kind,
                "scale": scale,
                "dark": dark,
                "shot": sp,
            })
        );
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    // Map AFTER painting initial ShmSurface + setting WM_NORMAL_HINTS (never configure_window after map!)
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    let _ = conn.flush();

    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Some(ref sp) = opts.shot {
        let _ = surf.save_png(sp);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "width": win_w,
                "height": win_h,
                "scale": scale,
                "dark": dark,
                "shot": sp,
            })
        );
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    if !opts.standalone {
        register_pid();
    }

    // Optional opt-in test control socket (for automated live X11 xtest verification)
    let test_listener: Option<UnixListener> = opts.test_sock.as_ref().and_then(|sp| {
        let _ = std::fs::remove_file(sp);
        if let Some(p) = sp.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let l = UnixListener::bind(sp).ok()?;
        let _ = l.set_nonblocking(true);
        Some(l)
    });

    let mut own_clip = String::new();
    let mut drag = DragMode::None;
    let mut last_click_time = Instant::now() - Duration::from_secs(10);
    let mut last_click_xy = (0i32, 0i32);
    let mut click_streak = 0u8;
    let mut last_blink = Instant::now();
    // Real focus state: a window that never gets focus (focus-stealing prevention, no WM)
    // must not blink its caret, and so wake up, forever. FocusIn turns blinking on.
    let mut has_focus = conn
        .get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.focus == win);
    let mut pending_destructive = PendingDestructive::None;
    let mut last_normal_geom: (i32, i32, u32, u32) = (init_x, init_y, win_w, win_h);
    // The scale `last_normal_geom`'s size was measured at.
    let mut last_normal_scale = scale;
    let mut geom_dirty_since: Option<Instant> = None;
    // An event x11rb had already queued when the loop was about to sleep (see step 6).
    let mut carry_ev: Option<Event> = None;

    let sync_title = |conn: &RustConnection, doc: &Document, last_title: &mut String| {
        let t = doc.window_title();
        if t != *last_title {
            set_window_title(conn, win, &atoms, &t);
            *last_title = t;
        }
    };

    // `geom`'s size is in px at `scale`: the scale the window had when that normal rect was taken,
    // which is not the current one when it was maximized on a monitor of another scale since.
    let save_window_geometry = |st: &mut NotepadSettings,
                                geom: (i32, i32, u32, u32),
                                scale: f32,
                                maximized: bool| {
        let (ox, oy, pw, ph) = geom;
        let lx = ((ox as f32) / pos_scale).round() as i32;
        let ly = ((oy as f32) / pos_scale).round() as i32;
        let lw = ((pw as f32) / scale).round().clamp(320.0, 3840.0) as i32;
        let lh = ((ph as f32) / scale).round().clamp(240.0, 2160.0) as i32;
        st.x = Some(lx);
        st.y = Some(ly);
        st.width = lw;
        st.height = lh;
        st.maximized = maximized;
        if !opts.standalone {
            let mut m = Map::new();
            m.insert("x".into(), json!(lx));
            m.insert("y".into(), json!(ly));
            m.insert("width".into(), json!(lw));
            m.insert("height".into(), json!(lh));
            m.insert("maximized".into(), Value::Bool(maximized));
            m.insert("zoom".into(), json!(st.zoom));
            st.save_changes(m);
        }
    };

    #[allow(clippy::too_many_arguments)]
    let request_destructive = |action: PendingDestructive,
                               doc: &mut Document,
                               st: &mut NotepadSettings,
                               ui: &mut UiState,
                               dark: bool,
                               own_clip: &str,
                               running: &mut bool,
                               pending_destructive: &mut PendingDestructive,
                               text: &mut TextEngine,
                               surf: &ShmSurface| {
        // The scale of now, not of when the window opened.
        let scale = scale_cell.get();
        let mut pump = || pump_parent_expose(&conn, win, gc, depth, surf, &atoms, own_clip);
        if !doc.is_modified() {
            finish_destructive(action, doc, st, ui, running, &mut pump);
            return;
        }
        if action == PendingDestructive::Exit && st.restore_unsaved && st.keep_on_close {
            let _ = session::save_snapshot(&sess_dir, &session_id, doc, true);
            *running = false;
            return;
        }
        let doc_label = doc
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| i18n::tr("Untitled").to_string());
        let mut dctx = DialogCtx {
            conn: &conn,
            screen_num,
            parent_win: win,
            parent_gc: gc,
            parent_surf: surf,
            atoms: &atoms,
            pkeys: &pkeys,
            text,
            scale,
            dark,
            accent: accent_cell.get(),
            own_clip,
            test_listener: test_listener.as_ref(),
        };
        match show_unsaved_dialog(&mut dctx, &doc_label, None) {
            UnsavedChoice::Cancel => {
                *pending_destructive = PendingDestructive::None;
                ui.focus = InputFocus::Editor;
            }
            UnsavedChoice::DontSave => {
                *pending_destructive = PendingDestructive::None;
                finish_destructive(action, doc, st, ui, running, &mut pump);
            }
            UnsavedChoice::Save => {
                if let Some(p) = doc.path.clone() {
                    match doc.save_to(&p) {
                        Ok(()) => {
                            *pending_destructive = PendingDestructive::None;
                            finish_destructive(action, doc, st, ui, running, &mut pump);
                        }
                        Err(e) => {
                            *pending_destructive = PendingDestructive::None;
                            ui.status_notice = Some(format!("Save error: {e}"));
                        }
                    }
                } else {
                    let start_dir = st.last_dir.clone();
                    match try_external_file_dialog(true, &start_dir, "Untitled.txt", &mut pump) {
                        ExternalFileChoice::Picked(chosen) => match doc.save_to(&chosen) {
                            Ok(()) => {
                                if let Some(par) = chosen.parent() {
                                    st.last_dir = par.to_string_lossy().into_owned();
                                }
                                *pending_destructive = PendingDestructive::None;
                                finish_destructive(action, doc, st, ui, running, &mut pump);
                            }
                            Err(e) => {
                                *pending_destructive = PendingDestructive::None;
                                ui.status_notice = Some(format!("Save error: {e}"));
                            }
                        },
                        ExternalFileChoice::Cancelled => {
                            // User cancelled Save As -> abort close/new/open!
                            *pending_destructive = PendingDestructive::None;
                            ui.focus = InputFocus::Editor;
                        }
                        ExternalFileChoice::Unavailable => {
                            *pending_destructive = action;
                            ui.bar_mode = BarMode::SavePath;
                            ui.path_input = if start_dir.is_empty() {
                                "Untitled.txt".to_string()
                            } else {
                                format!("{start_dir}/Untitled.txt")
                            };
                            ui.focus = InputFocus::BarPrimary;
                        }
                    }
                }
            }
        }
    };

    #[allow(clippy::too_many_arguments)]
    let execute_action = |act: &str,
                          doc: &mut Document,
                          st: &mut NotepadSettings,
                          ui: &mut UiState,
                          dark: &mut bool,
                          own_clip: &mut String,
                          running: &mut bool,
                          pending_destructive: &mut PendingDestructive,
                          text: &mut TextEngine,
                          ed_font: &mut EditorFont,
                          surf: &ShmSurface,
                          layout: &mut FrameLayout| {
        // The scale of now, not of when the window opened.
        let scale = scale_cell.get();
        let sync_lay = |layout: &mut FrameLayout,
                        text: &mut TextEngine,
                        ed_font: &mut EditorFont,
                        doc: &Document,
                        st: &NotepadSettings,
                        ui: &UiState| {
            refresh_layout(
                layout,
                text,
                ed_font,
                doc,
                st,
                ui,
                surf.width() as i32,
                surf.height() as i32,
                scale,
            );
        };
        ui.status_notice = None;
        match act {
            "file_new" => {
                request_destructive(
                    PendingDestructive::New,
                    doc,
                    st,
                    ui,
                    *dark,
                    own_clip,
                    running,
                    pending_destructive,
                    text,
                    surf,
                );
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "file_new_window" => {
                let _ = paths::spawn_reaped(
                    paths::self_command("nfua-notepad").arg("--standalone"),
                );
            }
            "file_open" => {
                request_destructive(
                    PendingDestructive::Open,
                    doc,
                    st,
                    ui,
                    *dark,
                    own_clip,
                    running,
                    pending_destructive,
                    text,
                    surf,
                );
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "file_save" => {
                if let Some(p) = doc.path.clone() {
                    match doc.save_to(&p) {
                        Ok(()) => ui.status_notice = Some(i18n::tr("Saved").to_string()),
                        Err(e) => ui.status_notice = Some(format!("Save error: {e}")),
                    }
                } else {
                    let start_dir = st.last_dir.clone();
                    match try_external_file_dialog(true, &start_dir, "Untitled.txt", &mut || {
                        pump_parent_expose(&conn, win, gc, depth, surf, &atoms, own_clip)
                    }) {
                        ExternalFileChoice::Picked(chosen) => match doc.save_to(&chosen) {
                            Ok(()) => {
                                if let Some(par) = chosen.parent() {
                                    st.last_dir = par.to_string_lossy().into_owned();
                                }
                                ui.status_notice = Some(i18n::tr("Saved").to_string());
                                sync_doc_mode_on_load(doc, st, ui, true);
                            }
                            Err(e) => ui.status_notice = Some(format!("Save error: {e}")),
                        },
                        ExternalFileChoice::Cancelled => {}
                        ExternalFileChoice::Unavailable => {
                            ui.bar_mode = BarMode::SavePath;
                            ui.path_input = if start_dir.is_empty() {
                                "Untitled.txt".to_string()
                            } else {
                                format!("{start_dir}/Untitled.txt")
                            };
                            ui.focus = InputFocus::BarPrimary;
                        }
                    }
                }
            }
            "file_save_as" => {
                let start_dir = doc
                    .path
                    .as_ref()
                    .and_then(|p| p.parent())
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| st.last_dir.clone());
                let def_name = doc.title_name();
                match try_external_file_dialog(true, &start_dir, &def_name, &mut || {
                    pump_parent_expose(&conn, win, gc, depth, surf, &atoms, own_clip)
                }) {
                    ExternalFileChoice::Picked(chosen) => match doc.save_to(&chosen) {
                        Ok(()) => {
                            if let Some(par) = chosen.parent() {
                                st.last_dir = par.to_string_lossy().into_owned();
                            }
                            ui.status_notice = Some(i18n::tr("Saved").to_string());
                            sync_doc_mode_on_load(doc, st, ui, true);
                        }
                        Err(e) => ui.status_notice = Some(format!("Save error: {e}")),
                    },
                    ExternalFileChoice::Cancelled => {}
                    ExternalFileChoice::Unavailable => {
                        ui.bar_mode = BarMode::SavePath;
                        ui.path_input = doc
                            .path
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Untitled.txt".to_string());
                        ui.focus = InputFocus::BarPrimary;
                    }
                }
            }
            "file_page_setup" => {
                let mut dctx = DialogCtx {
                    conn: &conn,
                    screen_num,
                    parent_win: win,
                    parent_gc: gc,
                    parent_surf: surf,
                    atoms: &atoms,
                    pkeys: &pkeys,
                    text,
                    scale,
                    dark: *dark,
                    accent: accent_cell.get(),
                    own_clip,
                    test_listener: test_listener.as_ref(),
                };
                if let Some(new_page) = show_page_setup_dialog(&mut dctx, &st.page) {
                    st.page = new_page;
                    if !opts.standalone {
                        let mut m = Map::new();
                        m.insert("page".into(), st.page.to_json());
                        st.save_changes(m);
                    }
                    ui.status_notice = Some(i18n::tr("Page Setup updated").to_string());
                }
            }
            "file_print" => {
                let mut dctx = DialogCtx {
                    conn: &conn,
                    screen_num,
                    parent_win: win,
                    parent_gc: gc,
                    parent_surf: surf,
                    atoms: &atoms,
                    pkeys: &pkeys,
                    text,
                    scale,
                    dark: *dark,
                    accent: accent_cell.get(),
                    own_clip,
                    test_listener: test_listener.as_ref(),
                };
                if let Some(msg) = show_print_dialog(&mut dctx, doc, &st.page, st.font_pt) {
                    ui.status_notice = Some(msg);
                }
            }
            "file_exit" => {
                request_destructive(
                    PendingDestructive::Exit,
                    doc,
                    st,
                    ui,
                    *dark,
                    own_clip,
                    running,
                    pending_destructive,
                    text,
                    surf,
                );
            }
            "edit_undo" => {
                doc.undo();
                sync_lay(layout, text, ed_font, doc, st, ui);
                ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
            }
            "edit_redo" => {
                doc.redo();
                sync_lay(layout, text, ed_font, doc, st, ui);
                ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
            }
            "edit_cut" => {
                if doc.has_selection() {
                    *own_clip = doc.selected_text_for_clipboard();
                    claim_clipboard(&conn, win, &atoms);
                    doc.delete_selection();
                    sync_lay(layout, text, ed_font, doc, st, ui);
                    ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
                }
            }
            "edit_copy" => {
                if doc.has_selection() {
                    *own_clip = doc.selected_text_for_clipboard();
                    claim_clipboard(&conn, win, &atoms);
                }
            }
            "edit_paste" => {
                if let Some(clip) = read_clipboard(&conn, win, &atoms, own_clip) {
                    doc.break_typing();
                    doc.insert_text(&clip, TypingKind::Other);
                    doc.break_typing();
                    sync_lay(layout, text, ed_font, doc, st, ui);
                    ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
                }
            }
            "edit_delete" => {
                doc.delete_selection();
                sync_lay(layout, text, ed_font, doc, st, ui);
                ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
            }
            "edit_search_google" => {
                if let Some(url) = build_google_search_url(&doc.selected_text()) {
                    launch_google_search(&url);
                }
            }
            "edit_find" => {
                if doc.has_selection() {
                    let (a, b) = doc.sel_range();
                    if a.line == b.line {
                        ui.find_query = doc.selected_text();
                    }
                }
                ui.bar_mode = BarMode::Find;
                ui.focus = InputFocus::BarPrimary;
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "edit_replace" => {
                if doc.has_selection() {
                    let (a, b) = doc.sel_range();
                    if a.line == b.line {
                        ui.find_query = doc.selected_text();
                    }
                }
                ui.bar_mode = BarMode::Replace;
                ui.focus = InputFocus::BarPrimary;
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "edit_find_next" | "edit_find_prev" => {
                let fwd = act == "edit_find_next";
                if ui.find_query.is_empty() {
                    ui.bar_mode = BarMode::Find;
                    ui.focus = InputFocus::BarPrimary;
                    sync_lay(layout, text, ed_font, doc, st, ui);
                } else if let Some((a, b)) =
                    doc.find(&ui.find_query, ui.match_case, fwd, ui.wrap_around, None)
                {
                    if fwd {
                        doc.select(a, b);
                    } else {
                        doc.select(b, a);
                    }
                    sync_lay(layout, text, ed_font, doc, st, ui);
                    ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
                } else {
                    ui.status_notice = Some(format!("Cannot find \"{}\"", ui.find_query));
                }
            }
            "edit_goto" => {
                ui.bar_mode = BarMode::GoTo;
                ui.goto_input = (doc.cur.line + 1).to_string();
                ui.goto_prefilled = true;
                ui.focus = InputFocus::BarPrimary;
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "edit_select_all" => {
                doc.select_all();
            }
            "edit_time_date" => {
                doc.break_typing();
                doc.insert_text(&current_time_date(), TypingKind::Other);
                doc.break_typing();
                sync_lay(layout, text, ed_font, doc, st, ui);
                ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
            }
            "edit_format_json" => match doc.format_json_in_place() {
                Ok(true) => {
                    sync_lay(layout, text, ed_font, doc, st, ui);
                    ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
                    ui.status_notice = Some(i18n::tr("Formatted JSON (2-space indent)").to_string());
                }
                Ok(false) => {
                    ui.status_notice = Some(i18n::tr("JSON is already formatted").to_string());
                }
                Err(msg) => {
                    ui.status_notice = Some(msg);
                }
            },
            "fmt_wrap" => {
                st.wrap = !st.wrap;
                if st.wrap {
                    ui.scroll_x = 0;
                }
                sync_lay(layout, text, ed_font, doc, st, ui);
                if !opts.standalone {
                    let mut m = Map::new();
                    m.insert("wrap".into(), Value::Bool(st.wrap));
                    st.save_changes(m);
                }
            }
            "fmt_font" => {
                let mut dctx = DialogCtx {
                    conn: &conn,
                    screen_num,
                    parent_win: win,
                    parent_gc: gc,
                    parent_surf: surf,
                    atoms: &atoms,
                    pkeys: &pkeys,
                    text,
                    scale,
                    dark: *dark,
                    accent: accent_cell.get(),
                    own_clip,
                    test_listener: test_listener.as_ref(),
                };
                let cur_mode = dctx.text.mode();
                if let Some(sel) = show_font_dialog(
                    &mut dctx,
                    st.font_family.as_deref(),
                    &st.font_style,
                    st.font_pt,
                    cur_mode,
                    None,
                ) {
                    st.font_family = Some(sel.family.clone());
                    st.font_style = sel.style.clone();
                    st.font_pt = sel.size_pt;
                    ed_font.set_font(st.font_family.as_deref(), &st.font_style);
                    sync_lay(layout, text, ed_font, doc, st, ui);
                    if !opts.standalone {
                        let mut m = Map::new();
                        m.insert("font_family".into(), Value::String(sel.family));
                        m.insert("font_style".into(), Value::String(sel.style));
                        m.insert("font_pt".into(), json!(sel.size_pt));
                        st.save_changes(m);
                    }
                }
            }
            "zoom_in" => {
                st.zoom = (st.zoom + 10).clamp(10, 500);
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "zoom_out" => {
                st.zoom = (st.zoom - 10).clamp(10, 500);
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            "zoom_reset" => {
                st.zoom = 100;
                sync_lay(layout, text, ed_font, doc, st, ui);
            }
            s if s.starts_with("zoom_set_") => {
                if let Ok(z) = s["zoom_set_".len()..].parse::<i32>() {
                    st.zoom = z.clamp(10, 500);
                    sync_lay(layout, text, ed_font, doc, st, ui);
                }
            }
            "view_statusbar" => {
                st.statusbar = !st.statusbar;
                sync_lay(layout, text, ed_font, doc, st, ui);
                if !opts.standalone {
                    let mut m = Map::new();
                    m.insert("statusbar".into(), Value::Bool(st.statusbar));
                    st.save_changes(m);
                }
            }
            "theme_follow" | "theme_dark" | "theme_light" => {
                let choice = &act["theme_".len()..];
                st.theme = choice.to_string();
                *dark = st.effective_dark();
                if !opts.standalone {
                    let mut m = Map::new();
                    m.insert("theme".into(), Value::String(choice.to_string()));
                    st.save_changes(m);
                }
            }
            "view_code_mode" | "view_super" => {
                let next = !(ui.code_mode || st.super_mode);
                set_code_mode(next, st, ui, opts.standalone);
                if next && doc.detected_lang().is_markdown() {
                    ui.status_notice = Some(
                        i18n::tr("Markdown Preview ready — click Preview in top bar").to_string(),
                    );
                }
                sync_lay(layout, text, ed_font, doc, st, ui);
                ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
            }
            "view_plain_mode" => {
                set_code_mode(false, st, ui, opts.standalone);
                sync_lay(layout, text, ed_font, doc, st, ui);
                ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
            }
            "view_md_preview" => {
                if (ui.code_mode || st.super_mode) && doc.detected_lang().is_markdown() {
                    ui.md_preview = !ui.md_preview;
                    ui.preview_scroll_px = 0;
                    sync_lay(layout, text, ed_font, doc, st, ui);
                    ensure_caret_visible(ed_font, doc, st, ui, layout, scale);
                }
            }
            "view_restore_unsaved" => {
                st.restore_unsaved = !st.restore_unsaved;
                if !st.restore_unsaved {
                    session::remove_entry(&sess_dir, &session_id);
                }
                if !opts.standalone {
                    let mut m = Map::new();
                    m.insert("restore_unsaved".into(), Value::Bool(st.restore_unsaved));
                    st.save_changes(m);
                }
            }
            "view_keep_on_close" => {
                st.keep_on_close = !st.keep_on_close;
                if !opts.standalone {
                    let mut m = Map::new();
                    m.insert("keep_on_close".into(), Value::Bool(st.keep_on_close));
                    st.save_changes(m);
                }
            }
            "view_discard_sessions" => {
                let removed = session::discard_orphans(&sess_dir);
                ui.status_notice = Some(if removed == 0 {
                    i18n::tr("No kept unsaved sessions to discard").to_string()
                } else {
                    format!("Discarded {removed} kept unsaved session(s)")
                });
            }
            "eol_lf" => doc.convert_eol(Eol::Lf),
            "eol_crlf" => doc.convert_eol(Eol::CrLf),
            "eol_cr" => doc.convert_eol(Eol::Cr),
            s if s.starts_with("enc_") => {
                if let Some(enc) = Encoding::from_key(&s["enc_".len()..]) {
                    doc.encoding = enc;
                    ui.status_notice = Some(format!("Encoding: {}", enc.short_label()));
                }
            }
            "help_view" => {
                let mut dctx = DialogCtx {
                    conn: &conn,
                    screen_num,
                    parent_win: win,
                    parent_gc: gc,
                    parent_surf: surf,
                    atoms: &atoms,
                    pkeys: &pkeys,
                    text,
                    scale,
                    dark: *dark,
                    accent: accent_cell.get(),
                    own_clip,
                    test_listener: test_listener.as_ref(),
                };
                show_help_dialog(&mut dctx, false, None);
            }
            "help_shortcuts" => {
                let mut dctx = DialogCtx {
                    conn: &conn,
                    screen_num,
                    parent_win: win,
                    parent_gc: gc,
                    parent_surf: surf,
                    atoms: &atoms,
                    pkeys: &pkeys,
                    text,
                    scale,
                    dark: *dark,
                    accent: accent_cell.get(),
                    own_clip,
                    test_listener: test_listener.as_ref(),
                };
                show_help_dialog(&mut dctx, true, None);
            }
            "help_about" => {
                let mut dctx = DialogCtx {
                    conn: &conn,
                    screen_num,
                    parent_win: win,
                    parent_gc: gc,
                    parent_surf: surf,
                    atoms: &atoms,
                    pkeys: &pkeys,
                    text,
                    scale,
                    dark: *dark,
                    accent: accent_cell.get(),
                    own_clip,
                    test_listener: test_listener.as_ref(),
                };
                show_about_dialog(&mut dctx, None);
            }
            _ => {}
        }
    };

    let xfd = conn.stream().as_raw_fd();
    let tfd = test_listener.as_ref().map(|l| l.as_raw_fd()).unwrap_or(-1);
    let wfd = theme_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let mut running = true;
    let mut layout_dirty = false;
    let mut saver = session::SessionSaver::new(
        !opts.standalone && opts.shot.is_none() && opts.test_sock.is_none(),
        sess_dir.clone(),
        session_id.clone(),
        session_has_entry,
    );

    // A repaint owed by an iteration that restarted at a new scale.
    let mut repaint_carry = false;
    while running && !STOP.load(Ordering::SeqCst) {
        let mut need_repaint = std::mem::take(&mut repaint_carry);
        let scale = scale_cell.get();

        // Live SIGUSR1 settings reload (`nfua-notepad-rs --set ...`)
        if RELOAD_SETTINGS.swap(false, Ordering::SeqCst) {
            i18n::reload_active_locale();
            st = NotepadSettings::load();
            dark = st.effective_dark();
            ui.code_mode = st.initial_code_mode(doc.is_explicit_code_file());
            if !ui.code_mode {
                ui.md_preview = false;
                ui.preview_scroll_px = 0;
            }
            text.reload_smoothing();
            ed_font.set_mode(text.mode());
            ed_font.set_font(st.font_family.as_deref(), &st.font_style);
            sync_title(&conn, &doc, &mut last_title);
            layout_dirty = true;
            need_repaint = true;
        }

        // Live theme.json / fonts.json / locale changes (Settings > Colors / Fonts / Language)
        if let Some(w) = theme_watcher.as_mut() {
            let changed = w.drain_changes();
            if changed.iter().any(|p| p == &theme_path) {
                let _ = apply_live_theme(&st, &theme::current_theme(), &mut dark, &accent_cell);
                need_repaint = true;
            }
            if changed.iter().any(|p| p == &fonts_path) {
                text.reload_smoothing();
                text.flush_cache();
                ed_font.set_mode(text.mode());
                ed_font.set_font(st.font_family.as_deref(), &st.font_style);
                layout_dirty = true;
                need_repaint = true;
            }
            if changed.iter().any(|p| p == &locale_path) {
                i18n::reload_active_locale();
                sync_title(&conn, &doc, &mut last_title);
                layout_dirty = true;
                need_repaint = true;
            }
        }

        // 1. Drain ALL pending X11 events before repainting (prevents MotionNotify flood & flicker!)
        while let Some(ev) = carry_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            // Moved to a monitor of another scale: new cursors and size hints now; the WM's
            // ConfigureNotify with the new size follows in this same drain.
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale_cell.set(ch.new);
                cursors.release(&conn);
                cursors = CursorSet::new(&conn, screen_num, ch.new);
                let (mw, mh) = ((320.0 * ch.new).round() as u32, (240.0 * ch.new).round() as u32);
                let (ox, oy, _, _) = last_normal_geom;
                set_wm_normal_hints(&conn, win, ox, oy, win_w, win_h, mw, mh, None, false);
                layout_dirty = true;
                need_repaint = true;
                // Everything after this event is handled at the new scale (next iteration),
                // including this event itself when it is the ConfigureNotify that brought the new
                // scale (a WM that sends no per-window scale): its size must not be lost.
                if matches!(ev, Event::ConfigureNotify(_)) {
                    carry_ev = Some(ev);
                }
                break;
            }
            match ev {
                Event::Expose(e) if e.count == 0 => {
                    need_repaint = true;
                }
                Event::ConfigureNotify(cf) => {
                    let nw = (cf.width as u32).max(160);
                    let nh = (cf.height as u32).max(120);
                    if nw != win_w || nh != win_h {
                        win_w = nw;
                        win_h = nh;
                        surf.ensure_size(&conn, win_w, win_h);
                        layout_dirty = true;
                        need_repaint = true;
                    }
                    if !is_maximized(&conn, win, &atoms) {
                        let (ox, oy) = outer_window_origin(&conn, win, root, &atoms);
                        let new_geom = (ox, oy, win_w, win_h);
                        if new_geom != last_normal_geom || last_normal_scale != scale_cell.get() {
                            last_normal_geom = new_geom;
                            last_normal_scale = scale_cell.get();
                            geom_dirty_since = Some(Instant::now());
                        }
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == atoms.wm_protocols
                        && cm.data.as_data32()[0] == atoms.wm_delete_window
                    {
                        execute_action(
                            "file_exit",
                            &mut doc,
                            &mut st,
                            &mut ui,
                            &mut dark,
                            &mut own_clip,
                            &mut running,
                            &mut pending_destructive,
                            &mut text,
                            &mut ed_font,
                            &surf,
                            &mut layout,
                        );
                        sync_title(&conn, &doc, &mut last_title);
                        need_repaint = true;
                    } else if let Some(ref mut xd) = xdnd {
                        let _ = xd.handle_client_message(&conn, win, &cm);
                    }
                }
                Event::SelectionNotify(sn) => {
                    if let Some(ref mut xd) = xdnd {
                        if let Some(paths) = xd.handle_selection_notify(&conn, win, &sn) {
                            let valid: Vec<PathBuf> =
                                paths.into_iter().filter(|p| p.is_file()).collect();
                            if let Some(first) = valid.first() {
                                let open_ok = if doc.is_modified() {
                                    let doc_label = doc
                                        .path
                                        .as_ref()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| i18n::tr("Untitled").to_string());
                                    let mut dctx = DialogCtx {
                                        conn: &conn,
                                        screen_num,
                                        parent_win: win,
                                        parent_gc: gc,
                                        parent_surf: &surf,
                                        atoms: &atoms,
                                        pkeys: &pkeys,
                                        text: &mut text,
                                        scale,
                                        dark,
                                        accent: accent_cell.get(),
                                        own_clip: &own_clip,
                                        test_listener: test_listener.as_ref(),
                                    };
                                    match show_unsaved_dialog(&mut dctx, &doc_label, None) {
                                        UnsavedChoice::Cancel => false,
                                        UnsavedChoice::DontSave => true,
                                        UnsavedChoice::Save => {
                                            if let Some(p) = doc.path.clone() {
                                                doc.save_to(&p).is_ok()
                                            } else {
                                                false
                                            }
                                        }
                                    }
                                } else {
                                    true
                                };
                                if open_ok {
                                    match Document::load_file(first, st.new_eol) {
                                        Ok(d) => {
                                            doc = d;
                                            ui.scroll_row = 0;
                                            ui.scroll_x = 0;
                                            ui.focus = InputFocus::Editor;
                                            sync_doc_mode_on_load(&doc, &st, &mut ui, false);
                                            sync_title(&conn, &doc, &mut last_title);
                                            layout_dirty = true;
                                            need_repaint = true;
                                        }
                                        Err(e) => {
                                            ui.status_notice = Some(e);
                                            need_repaint = true;
                                        }
                                    }
                                }
                                if valid.len() > 1 {
                                    for extra in &valid[1..] {
                                        let _ = paths::spawn_reaped(
                                            paths::self_command("nfua-notepad").arg(extra),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(&conn, &atoms, &req, &own_clip);
                }
                Event::FocusIn(_) => {
                    has_focus = true;
                    ui.caret_visible = true;
                    last_blink = Instant::now();
                    need_repaint = true;
                }
                Event::FocusOut(_) => {
                    has_focus = false;
                    ui.caret_visible = false;
                    need_repaint = true;
                }
                Event::LeaveNotify(_) => {
                    if ui.hover != HoverTarget::None {
                        ui.hover = HoverTarget::None;
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(m) => {
                    if layout_dirty && drag != DragMode::None {
                        refresh_layout(
                            &mut layout,
                            &mut text,
                            &mut ed_font,
                            &doc,
                            &st,
                            &ui,
                            win_w as i32,
                            win_h as i32,
                            scale,
                        );
                        layout_dirty = false;
                    }
                    let (px, py) = (m.event_x as i32, m.event_y as i32);

                    // Update themed HiDPI I-beam vs desktop-inherited Arrow cursor only when crossing regions
                    let in_text = (layout.editor_rect.contains(px, py) && px >= layout.gutter_w)
                        || layout.bar_primary_rect.is_some_and(|r| r.contains(px, py))
                        || layout.bar_secondary_rect.is_some_and(|r| r.contains(px, py));
                    cursors.set_ibeam(&conn, win, in_text);

                    match drag {
                        DragMode::CharSelect => {
                            let new_pos = hit_test_editor(
                                &mut ed_font, &doc, &st, &ui, &layout, scale, (px, py),
                            );
                            let mut changed = false;
                            if py < layout.editor_rect.y && ui.scroll_row > 0 {
                                ui.scroll_row -= 1;
                                changed = true;
                            } else if py > layout.editor_rect.y + layout.editor_rect.h {
                                let max_top = layout.total_rows.saturating_sub(layout.visible_rows);
                                if ui.scroll_row < max_top {
                                    ui.scroll_row += 1;
                                    changed = true;
                                }
                            }
                            if new_pos != doc.cur {
                                doc.set_cursor(new_pos, true);
                                ui.caret_visible = true;
                                last_blink = Instant::now();
                                changed = true;
                            }
                            if changed {
                                need_repaint = true;
                            }
                        }
                        DragMode::WordSelect(orig_a, orig_b) => {
                            let pos = hit_test_editor(
                                &mut ed_font, &doc, &st, &ui, &layout, scale, (px, py),
                            );
                            let (wa, wb) = doc.word_at(pos);
                            let (new_anc, new_cur) = if pos < orig_a {
                                (orig_b, wa)
                            } else {
                                (orig_a, wb.max(orig_b))
                            };
                            if new_anc != doc.anc || new_cur != doc.cur {
                                doc.select(new_anc, new_cur);
                                need_repaint = true;
                            }
                        }
                        DragMode::LineSelect(orig_line) => {
                            let pos = hit_test_editor(
                                &mut ed_font, &doc, &st, &ui, &layout, scale, (px, py),
                            );
                            let (a, b) = if pos.line < orig_line {
                                (
                                    Pos::new(orig_line, doc.line_char_len(orig_line)),
                                    Pos::new(pos.line, 0),
                                )
                            } else {
                                (
                                    Pos::new(orig_line, 0),
                                    Pos::new(pos.line, doc.line_char_len(pos.line)),
                                )
                            };
                            if a != doc.anc || b != doc.cur {
                                doc.select(a, b);
                                need_repaint = true;
                            }
                        }
                        DragMode::VScroll { grab_offset } => {
                            if let (Some(track), Some(thumb)) =
                                (layout.vscroll_track, layout.vscroll_thumb)
                            {
                                let avail = (track.h - thumb.h).max(1);
                                let rel = (py - track.y - grab_offset).clamp(0, avail);
                                let max_s = layout.total_rows.saturating_sub(layout.visible_rows);
                                let ns =
                                    ((rel as f32 / avail as f32) * max_s as f32).round() as usize;
                                if ns != ui.scroll_row {
                                    ui.scroll_row = ns;
                                    need_repaint = true;
                                }
                            }
                        }
                        DragMode::HScroll { grab_offset } => {
                            if let (Some(track), Some(thumb)) =
                                (layout.hscroll_track, layout.hscroll_thumb)
                            {
                                let avail = (track.w - thumb.w).max(1);
                                let rel = (px - track.x - grab_offset).clamp(0, avail);
                                let view_w = (layout.editor_rect.w
                                    - (layout.text_x0 - layout.editor_rect.x))
                                    .max(1);
                                let max_s = (layout.max_line_w - view_w).max(0);
                                let ns =
                                    ((rel as f32 / avail as f32) * max_s as f32).round() as i32;
                                if ns != ui.scroll_x {
                                    ui.scroll_x = ns;
                                    need_repaint = true;
                                }
                            }
                        }
                        DragMode::PreviewScroll { grab_offset } => {
                            if let (Some(track), Some(thumb)) =
                                (layout.preview_scroll_track, layout.preview_scroll_thumb)
                            {
                                let avail = (track.h - thumb.h).max(1);
                                let rel = (py - track.y - grab_offset).clamp(0, avail);
                                let ns = ((rel as f32 / avail as f32)
                                    * (layout.preview_max_scroll as f32))
                                    .round() as i32;
                                let ns = ns.clamp(0, layout.preview_max_scroll);
                                if ns != ui.preview_scroll_px {
                                    ui.preview_scroll_px = ns;
                                    need_repaint = true;
                                }
                            }
                        }
                        DragMode::None => {
                            let mut new_hover = HoverTarget::None;
                            for (i, r) in layout.menu_rects.iter().enumerate() {
                                if r.contains(px, py) {
                                    new_hover = HoverTarget::MenuItem(i);
                                    break;
                                }
                            }
                            if new_hover == HoverTarget::None
                                && layout.preview_pill_rect.is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::PreviewToggle;
                            }
                            if new_hover == HoverTarget::None
                                && layout.plain_pill_rect.is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::ModePlain;
                            }
                            if new_hover == HoverTarget::None
                                && layout.code_pill_rect.is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::ModeCode;
                            }
                            if new_hover == HoverTarget::None
                                && layout.plain_pill_rect.is_none()
                                && layout.mode_toggle_rect.is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::ModeCompactToggle;
                            }
                            if new_hover == HoverTarget::None {
                                for &(r, btn) in &layout.bar_buttons {
                                    if r.contains(px, py) {
                                        new_hover = HoverTarget::BarButton(btn);
                                        break;
                                    }
                                }
                            }
                            if new_hover == HoverTarget::None
                                && layout.vscroll_thumb.is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::VScrollThumb;
                            }
                            if new_hover == HoverTarget::None
                                && layout.hscroll_thumb.is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::HScrollThumb;
                            }
                            if new_hover == HoverTarget::None
                                && layout
                                    .preview_scroll_thumb
                                    .is_some_and(|r| r.contains(px, py))
                            {
                                new_hover = HoverTarget::PreviewScrollThumb;
                            }
                            if new_hover != ui.hover {
                                ui.hover = new_hover;
                                need_repaint = true;
                            }
                        }
                    }
                }
                Event::ButtonRelease(br) => {
                    if br.detail == 1 {
                        drag = DragMode::None;
                    }
                }
                Event::ButtonPress(bp) => {
                    if layout_dirty {
                        refresh_layout(
                            &mut layout,
                            &mut text,
                            &mut ed_font,
                            &doc,
                            &st,
                            &ui,
                            win_w as i32,
                            win_h as i32,
                            scale,
                        );
                        layout_dirty = false;
                    }
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let shift = bp.state.contains(KeyButMask::SHIFT);
                    let ctrl = bp.state.contains(KeyButMask::CONTROL);

                    // Mouse wheel (4 = up, 5 = down, 6 = left, 7 = right)
                    if bp.detail == 4 || bp.detail == 5 {
                        let dir = if bp.detail == 4 { -1i32 } else { 1i32 };
                        if ctrl {
                            st.zoom = (st.zoom - dir * 10).clamp(10, 500);
                            layout_dirty = true;
                            need_repaint = true;
                        } else if layout.preview_rect.is_some_and(|r| r.contains(px, py)) {
                            let step = (48.0 * scale).round() as i32;
                            let ns = (ui.preview_scroll_px + dir * step)
                                .clamp(0, layout.preview_max_scroll);
                            if ns != ui.preview_scroll_px {
                                ui.preview_scroll_px = ns;
                                need_repaint = true;
                            }
                        } else if shift && !st.wrap {
                            let step = (48.0 * scale).round() as i32;
                            let view_w = (layout.editor_rect.w
                                - (layout.text_x0 - layout.editor_rect.x))
                                .max(1);
                            let max_s = (layout.max_line_w - view_w).max(0);
                            let ns = (ui.scroll_x + dir * step).clamp(0, max_s);
                            if ns != ui.scroll_x {
                                ui.scroll_x = ns;
                                need_repaint = true;
                            }
                        } else {
                            let max_s = layout.total_rows.saturating_sub(layout.visible_rows);
                            let ns = if dir < 0 {
                                ui.scroll_row.saturating_sub(3)
                            } else {
                                (ui.scroll_row + 3).min(max_s)
                            };
                            if ns != ui.scroll_row {
                                ui.scroll_row = ns;
                                need_repaint = true;
                            }
                        }
                        continue;
                    }
                    if (bp.detail == 6 || bp.detail == 7) && !st.wrap {
                        let dir = if bp.detail == 6 { -1 } else { 1 };
                        let step = (48.0 * scale).round() as i32;
                        let view_w = (layout.editor_rect.w
                            - (layout.text_x0 - layout.editor_rect.x))
                            .max(1);
                        let max_s = (layout.max_line_w - view_w).max(0);
                        let ns = (ui.scroll_x + dir * step).clamp(0, max_s);
                        if ns != ui.scroll_x {
                            ui.scroll_x = ns;
                            need_repaint = true;
                        }
                        continue;
                    }

                    // Left button click
                    if bp.detail == 1 {
                        // 1. Menu Bar click -> open themed dropdown popup
                        let mut hit_menu = None;
                        for (i, r) in layout.menu_rects.iter().enumerate() {
                            if r.contains(px, py) {
                                hit_menu = Some((i, *r));
                                break;
                            }
                        }
                        if let Some((mut midx, _)) = hit_menu {
                            let (rx, ry) = window_root_origin(&conn, win, root);
                            let has_clip = clipboard_has_owner(&conn, win, &atoms, &own_clip);
                            let menubar_rects: Vec<(i32, i32, i32, i32)> = layout
                                .menu_rects
                                .iter()
                                .map(|r| (rx + r.x, ry + r.y, r.w, r.h))
                                .collect();
                            let mut chosen: Option<String> = None;
                            saver.save_now(&doc, st.restore_unsaved);
                            while !stop_requested() {
                                ui.active_menu = Some(midx);
                                layout = render_frame(
                                    &mut surf,
                                    &mut text,
                                    &mut ed_font,
                                    &doc,
                                    &st,
                                    &ui,
                                    scale,
                                    dark,
                                    accent_cell.get(),
                                );
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();

                                let items = build_top_menu(
                                    midx,
                                    &doc,
                                    &st,
                                    ui.code_mode || st.super_mode,
                                    ui.md_preview,
                                    has_clip,
                                );
                                let mx_anchor = layout
                                    .menu_rects
                                    .get(midx)
                                    .map(|r| rx + r.x)
                                    .unwrap_or(rx);
                                let mut on_expose = || {
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                let outcome = with_stoppable_menu(&conn, win, &STOP, || {
                                    show_menubar_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        &mut text,
                                        &mut icons,
                                        &items,
                                        mx_anchor,
                                        ry + layout.menu_bar_rect.h,
                                        scale,
                                        None,
                                        Some(!dark),
                                        Some(&mut on_expose),
                                        &menubar_rects,
                                        midx,
                                    )
                                });
                                match outcome {
                                    MenuOutcome::Picked(act) => {
                                        chosen = Some(act);
                                        break;
                                    }
                                    MenuOutcome::SwitchMenu(next_idx) => {
                                        midx = next_idx;
                                    }
                                    MenuOutcome::Closed => break,
                                }
                            }
                            ui.active_menu = None;
                            if let Some(act) = chosen {
                                execute_action(
                                    &act,
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                                sync_title(&conn, &doc, &mut last_title);
                            }
                            need_repaint = true;
                            continue;
                        }

                        // 1b. Right-aligned 1-click Plain / Code & Markdown Preview pills
                        if layout.preview_pill_rect.is_some_and(|r| r.contains(px, py)) {
                            execute_action(
                                "view_md_preview",
                                &mut doc,
                                &mut st,
                                &mut ui,
                                &mut dark,
                                &mut own_clip,
                                &mut running,
                                &mut pending_destructive,
                                &mut text,
                                &mut ed_font,
                                &surf,
                                &mut layout,
                            );
                            need_repaint = true;
                            continue;
                        }
                        if layout.code_pill_rect.is_some_and(|r| r.contains(px, py)) {
                            set_code_mode(true, &mut st, &mut ui, opts.standalone);
                            if doc.detected_lang().is_markdown() {
                                ui.status_notice = Some(
                                    i18n::tr("Markdown Preview ready — click Preview in top bar")
                                        .to_string(),
                                );
                            } else {
                                ui.status_notice = None;
                            }
                            sync_title(&conn, &doc, &mut last_title);
                            layout_dirty = true;
                            need_repaint = true;
                            continue;
                        }
                        if layout.plain_pill_rect.is_some_and(|r| r.contains(px, py)) {
                            set_code_mode(false, &mut st, &mut ui, opts.standalone);
                            ui.status_notice = None;
                            sync_title(&conn, &doc, &mut last_title);
                            layout_dirty = true;
                            need_repaint = true;
                            continue;
                        }
                        if layout.plain_pill_rect.is_none()
                            && layout.mode_toggle_rect.is_some_and(|r| r.contains(px, py))
                        {
                            execute_action(
                                "view_code_mode",
                                &mut doc,
                                &mut st,
                                &mut ui,
                                &mut dark,
                                &mut own_clip,
                                &mut running,
                                &mut pending_destructive,
                                &mut text,
                                &mut ed_font,
                                &surf,
                                &mut layout,
                            );
                            sync_title(&conn, &doc, &mut last_title);
                            need_repaint = true;
                            continue;
                        }

                        // 2. Inline Bar clicks (inputs & buttons)
                        if layout.bar_primary_rect.is_some_and(|r| r.contains(px, py)) {
                            ui.focus = InputFocus::BarPrimary;
                            ui.caret_visible = true;
                            last_blink = Instant::now();
                            need_repaint = true;
                            continue;
                        }
                        if layout.bar_secondary_rect.is_some_and(|r| r.contains(px, py)) {
                            ui.focus = InputFocus::BarSecondary;
                            ui.caret_visible = true;
                            last_blink = Instant::now();
                            need_repaint = true;
                            continue;
                        }
                        let mut hit_btn = None;
                        for &(r, btn) in &layout.bar_buttons {
                            if r.contains(px, py) {
                                hit_btn = Some(btn);
                                break;
                            }
                        }
                        if let Some(btn) = hit_btn {
                            match btn {
                                BarBtn::FindNext => execute_action(
                                    "edit_find_next",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                ),
                                BarBtn::FindPrev => execute_action(
                                    "edit_find_prev",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                ),
                                BarBtn::ReplaceOne => {
                                    if !doc.replace_current(
                                        &ui.find_query,
                                        &ui.repl_query,
                                        ui.match_case,
                                        ui.wrap_around,
                                    ) {
                                        ui.status_notice =
                                            Some(format!("Cannot find \"{}\"", ui.find_query));
                                    } else {
                                        ensure_caret_visible(
                                            &mut ed_font, &doc, &st, &mut ui, &layout, scale,
                                        );
                                        sync_title(&conn, &doc, &mut last_title);
                                    }
                                }
                                BarBtn::ReplaceAll => {
                                    let n = doc.replace_all(
                                        &ui.find_query,
                                        &ui.repl_query,
                                        ui.match_case,
                                    );
                                    ui.status_notice = Some(if n == 0 {
                                        format!("Cannot find \"{}\"", ui.find_query)
                                    } else {
                                        format!("Replaced {n} occurrence(s)")
                                    });
                                    sync_title(&conn, &doc, &mut last_title);
                                }
                                BarBtn::ToggleCase => ui.match_case = !ui.match_case,
                                BarBtn::ToggleWrap => ui.wrap_around = !ui.wrap_around,
                                BarBtn::Encoding => {
                                    let (ox, oy) = window_root_origin(&conn, win, root);
                                    let btn_r = layout
                                        .bar_buttons
                                        .iter()
                                        .find(|(_, b)| *b == BarBtn::Encoding)
                                        .map(|(r, _)| *r)
                                        .unwrap_or_else(|| crate::ui::Rect::new(px, py, 1, 1));
                                    let items = build_encoding_menu(doc.encoding);
                                    let mut on_expose = || {
                                        let _ = surf.present(&conn, win, gc, depth);
                                    };
                                    saver.save_now(&doc, st.restore_unsaved);
                                    let picked = with_stoppable_menu(&conn, win, &STOP, || {
                                        show_context_menu_with_expose(
                                            &conn,
                                            screen_num,
                                            &mut text,
                                            &mut icons,
                                            &items,
                                            ox + btn_r.x,
                                            oy + btn_r.y + btn_r.h,
                                            scale,
                                            None,
                                            Some(!dark),
                                            Some(&mut on_expose),
                                        )
                                    });
                                    if let Some(act) = picked {
                                        execute_action(
                                            &act,
                                            &mut doc,
                                            &mut st,
                                            &mut ui,
                                            &mut dark,
                                            &mut own_clip,
                                            &mut running,
                                            &mut pending_destructive,
                                            &mut text,
                                            &mut ed_font,
                                            &surf,
                                            &mut layout,
                                        );
                                    }
                                }
                                BarBtn::Confirm => match ui.bar_mode {
                                    BarMode::GoTo => {
                                        if let Ok(n) = ui.goto_input.trim().parse::<usize>() {
                                            if n >= 1 && n <= doc.lines.len() {
                                                doc.set_cursor(Pos::new(n - 1, 0), false);
                                                ensure_caret_visible(
                                                    &mut ed_font,
                                                    &doc,
                                                    &st,
                                                    &mut ui,
                                                    &layout,
                                                    scale,
                                                );
                                                ui.bar_mode = BarMode::None;
                                                ui.focus = InputFocus::Editor;
                                            } else {
                                                ui.status_notice = Some(
                                                    i18n::tr("Line number beyond total lines")
                                                        .to_string(),
                                                );
                                            }
                                        }
                                    }
                                    BarMode::OpenPath => {
                                        let p = PathBuf::from(ui.path_input.trim());
                                        match Document::load_file(&p, st.new_eol) {
                                            Ok(d) => {
                                                doc = d;
                                                ui.scroll_row = 0;
                                                ui.scroll_x = 0;
                                                ui.bar_mode = BarMode::None;
                                                ui.focus = InputFocus::Editor;
                                                sync_doc_mode_on_load(&doc, &st, &mut ui, false);
                                                sync_title(&conn, &doc, &mut last_title);
                                            }
                                            Err(e) => ui.status_notice = Some(e),
                                        }
                                    }
                                    BarMode::SavePath => {
                                        let p = PathBuf::from(ui.path_input.trim());
                                        match doc.save_to(&p) {
                                            Ok(()) => {
                                                ui.bar_mode = BarMode::None;
                                                ui.focus = InputFocus::Editor;
                                                ui.status_notice =
                                                    Some(i18n::tr("Saved").to_string());
                                                sync_doc_mode_on_load(&doc, &st, &mut ui, true);
                                                sync_title(&conn, &doc, &mut last_title);
                                                let pend = pending_destructive;
                                                pending_destructive = PendingDestructive::None;
                                                finish_destructive(
                                                    pend,
                                                    &mut doc,
                                                    &mut st,
                                                    &mut ui,
                                                    &mut running,
                                                    &mut || {
                                                        pump_parent_expose(
                                                            &conn, win, gc, depth, &surf, &atoms,
                                                            &own_clip,
                                                        )
                                                    },
                                                );
                                                sync_title(&conn, &doc, &mut last_title);
                                            }
                                            Err(e) => ui.status_notice = Some(e),
                                        }
                                    }
                                    _ => {}
                                },
                                BarBtn::Close => {
                                    ui.bar_mode = BarMode::None;
                                    ui.focus = InputFocus::Editor;
                                    pending_destructive = PendingDestructive::None;
                                }
                            }
                            layout_dirty = true;
                            need_repaint = true;
                            continue;
                        }

                        // 3. Vertical & horizontal scrollbar click / drag
                        if let Some(track) = layout.vscroll_track {
                            if track.contains(px, py) {
                                if let Some(thumb) = layout.vscroll_thumb {
                                    if thumb.contains(px, py) {
                                        drag = DragMode::VScroll {
                                            grab_offset: py - thumb.y,
                                        };
                                    } else {
                                        let page = layout.visible_rows.saturating_sub(1).max(1);
                                        let max_s =
                                            layout.total_rows.saturating_sub(layout.visible_rows);
                                        if py < thumb.y {
                                            ui.scroll_row = ui.scroll_row.saturating_sub(page);
                                        } else {
                                            ui.scroll_row = (ui.scroll_row + page).min(max_s);
                                        }
                                        need_repaint = true;
                                    }
                                }
                                continue;
                            }
                        }
                        if let Some(track) = layout.hscroll_track {
                            if track.contains(px, py) {
                                if let Some(thumb) = layout.hscroll_thumb {
                                    if thumb.contains(px, py) {
                                        drag = DragMode::HScroll {
                                            grab_offset: px - thumb.x,
                                        };
                                    } else {
                                        let step = (layout.editor_rect.w / 2).max(40);
                                        let view_w = (layout.editor_rect.w
                                            - (layout.text_x0 - layout.editor_rect.x))
                                            .max(1);
                                        let max_s = (layout.max_line_w - view_w).max(0);
                                        if px < thumb.x {
                                            ui.scroll_x = (ui.scroll_x - step).max(0);
                                        } else {
                                            ui.scroll_x = (ui.scroll_x + step).min(max_s);
                                        }
                                        need_repaint = true;
                                    }
                                }
                                continue;
                            }
                        }
                        if let Some(track) = layout.preview_scroll_track {
                            if track.contains(px, py) {
                                if let Some(thumb) = layout.preview_scroll_thumb {
                                    if thumb.contains(px, py) {
                                        drag = DragMode::PreviewScroll {
                                            grab_offset: py - thumb.y,
                                        };
                                    } else {
                                        let page =
                                            (layout.preview_rect.map(|r| r.h).unwrap_or(200) - 24)
                                                .max(40);
                                        if py < thumb.y {
                                            ui.preview_scroll_px =
                                                (ui.preview_scroll_px - page).max(0);
                                        } else {
                                            ui.preview_scroll_px = (ui.preview_scroll_px + page)
                                                .min(layout.preview_max_scroll);
                                        }
                                        need_repaint = true;
                                    }
                                }
                                continue;
                            }
                        }

                        // 4. Status Bar clickable cells
                        let mut hit_status = None;
                        for &(r, key) in &layout.status_cells {
                            if r.contains(px, py) {
                                hit_status = Some((key, r));
                                break;
                            }
                        }
                        if let Some((key, crect)) = hit_status {
                            let items = build_status_cell_menu(key, &doc, &st);
                            if !items.is_empty() {
                                let (rx, ry) = window_root_origin(&conn, win, root);
                                let est_h = (items.len() as i32) * ((30.0 * scale).round() as i32)
                                    + (14.0 * scale).round() as i32;
                                let pop_y = (ry + crect.y - est_h).max(2);
                                let mut on_expose = || {
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                saver.save_now(&doc, st.restore_unsaved);
                                let picked = with_stoppable_menu(&conn, win, &STOP, || {
                                    show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        &mut text,
                                        &mut icons,
                                        &items,
                                        rx + crect.x,
                                        pop_y,
                                        scale,
                                        None,
                                        Some(!dark),
                                        Some(&mut on_expose),
                                    )
                                });
                                if let Some(act) = picked {
                                    execute_action(
                                        &act,
                                        &mut doc,
                                        &mut st,
                                        &mut ui,
                                        &mut dark,
                                        &mut own_clip,
                                        &mut running,
                                        &mut pending_destructive,
                                        &mut text,
                                        &mut ed_font,
                                        &surf,
                                        &mut layout,
                                    );
                                    sync_title(&conn, &doc, &mut last_title);
                                    need_repaint = true;
                                }
                            }
                            continue;
                        }

                        // 5. Editor click -> exact glyph hit-test, double-click word, triple-click line!
                        if layout.editor_rect.contains(px, py) {
                            ui.focus = InputFocus::Editor;
                            ui.caret_visible = true;
                            last_blink = Instant::now();
                            doc.break_typing();

                            let now = Instant::now();
                            let tol = (6.0 * scale).round() as i32;
                            let near = (px - last_click_xy.0).abs() <= tol
                                && (py - last_click_xy.1).abs() <= tol;
                            if now.duration_since(last_click_time) <= Duration::from_millis(400)
                                && near
                            {
                                click_streak = (click_streak % 3) + 1;
                            } else {
                                click_streak = 1;
                            }
                            last_click_time = now;
                            last_click_xy = (px, py);

                            let pos = hit_test_editor(
                                &mut ed_font, &doc, &st, &ui, &layout, scale, (px, py),
                            );
                            match click_streak {
                                2 => {
                                    let (wa, wb) = doc.word_at(pos);
                                    doc.select(wa, wb);
                                    drag = DragMode::WordSelect(wa, wb);
                                }
                                3 => {
                                    let (la, lb) = doc.line_range(pos.line);
                                    doc.select(la, lb);
                                    drag = DragMode::LineSelect(pos.line);
                                }
                                _ => {
                                    doc.set_cursor(pos, shift);
                                    drag = DragMode::CharSelect;
                                }
                            }
                            need_repaint = true;
                        }
                    } else if bp.detail == 3 && layout.editor_rect.contains(px, py) {
                        // Right-click in editor -> classic Notepad context menu (with Search the web...)
                        let pos = hit_test_editor(
                            &mut ed_font, &doc, &st, &ui, &layout, scale, (px, py),
                        );
                        let (sa, sb) = doc.sel_range();
                        if sa == sb || pos < sa || pos > sb {
                            doc.set_cursor(pos, false);
                            layout = render_frame(
                                &mut surf,
                                &mut text,
                                &mut ed_font,
                                &doc,
                                &st,
                                &ui,
                                scale,
                                dark,
                                accent_cell.get(),
                            );
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        }
                        let (rx, ry) = window_root_origin(&conn, win, root);
                        let has_clip = clipboard_has_owner(&conn, win, &atoms, &own_clip);
                        let items = build_editor_context_menu(&doc, has_clip);
                        let mut on_expose = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        saver.save_now(&doc, st.restore_unsaved);
                        let picked = with_stoppable_menu(&conn, win, &STOP, || {
                            show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons,
                                &items,
                                rx + px,
                                ry + py,
                                scale,
                                None,
                                Some(!dark),
                                Some(&mut on_expose),
                            )
                        });
                        if let Some(act) = picked {
                            execute_action(
                                &act,
                                &mut doc,
                                &mut st,
                                &mut ui,
                                &mut dark,
                                &mut own_clip,
                                &mut running,
                                &mut pending_destructive,
                                &mut text,
                                &mut ed_font,
                                &surf,
                                &mut layout,
                            );
                            sync_title(&conn, &doc, &mut last_title);
                        }
                        need_repaint = true;
                    }
                }
                Event::KeyPress(kp) => {
                    if layout_dirty {
                        refresh_layout(
                            &mut layout,
                            &mut text,
                            &mut ed_font,
                            &doc,
                            &st,
                            &ui,
                            win_w as i32,
                            win_h as i32,
                            scale,
                        );
                        layout_dirty = false;
                    }
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let ks = pkeys.group0_keysym(kp.detail);
                    ui.caret_visible = true;
                    last_blink = Instant::now();

                    // Alt+Backspace -> Undo
                    if alt && !ctrl && ks == XK_BACKSPACE && ui.focus == InputFocus::Editor {
                        execute_action(
                            "edit_undo",
                            &mut doc,
                            &mut st,
                            &mut ui,
                            &mut dark,
                            &mut own_clip,
                            &mut running,
                            &mut pending_destructive,
                            &mut text,
                            &mut ed_font,
                            &surf,
                            &mut layout,
                        );
                        sync_title(&conn, &doc, &mut last_title);
                        need_repaint = true;
                        continue;
                    }

                    // Global window shortcuts (layout-independent physical keycode!)
                    if ctrl && !alt {
                        let ch_low = shortcut_char(ks);
                        let act_opt: Option<&str> = match (ch_low, shift, ks) {
                            ('q', _, _) => Some("file_exit"),
                            ('n', false, _) => Some("file_new"),
                            ('n', true, _) => Some("file_new_window"),
                            ('o', false, _) => Some("file_open"),
                            ('s', false, _) => Some("file_save"),
                            ('s', true, _) => Some("file_save_as"),
                            ('p', false, _) => Some("file_print"),
                            ('e', false, _) => Some("edit_search_google"),
                            ('f', false, _) => Some("edit_find"),
                            ('f', true, _) => Some("edit_format_json"),
                            ('h', false, _) => Some("edit_replace"),
                            ('g', false, _) => Some("edit_goto"),
                            ('m', true, _) | ('u', true, _) => Some("view_code_mode"),
                            ('=', _, _) | ('+', _, _) | (_, _, XK_KP_ADD) => Some("zoom_in"),
                            ('-', _, _) | (_, _, XK_KP_SUBTRACT) => Some("zoom_out"),
                            ('0', false, _) => Some("zoom_reset"),
                            _ => None,
                        };
                        if let Some(act) = act_opt {
                            execute_action(
                                act,
                                &mut doc,
                                &mut st,
                                &mut ui,
                                &mut dark,
                                &mut own_clip,
                                &mut running,
                                &mut pending_destructive,
                                &mut text,
                                &mut ed_font,
                                &surf,
                                &mut layout,
                            );
                            sync_title(&conn, &doc, &mut last_title);
                            need_repaint = true;
                            continue;
                        }
                    }

                    if ks == XK_F1 && !ctrl && !alt {
                        execute_action(
                            "help_view",
                            &mut doc,
                            &mut st,
                            &mut ui,
                            &mut dark,
                            &mut own_clip,
                            &mut running,
                            &mut pending_destructive,
                            &mut text,
                            &mut ed_font,
                            &surf,
                            &mut layout,
                        );
                        need_repaint = true;
                        continue;
                    }
                    if ks == XK_F3 {
                        let act = if shift { "edit_find_prev" } else { "edit_find_next" };
                        execute_action(
                            act,
                            &mut doc,
                            &mut st,
                            &mut ui,
                            &mut dark,
                            &mut own_clip,
                            &mut running,
                            &mut pending_destructive,
                            &mut text,
                            &mut ed_font,
                            &surf,
                            &mut layout,
                        );
                        need_repaint = true;
                        continue;
                    }
                    if ks == XK_F5 && ui.focus == InputFocus::Editor {
                        execute_action(
                            "edit_time_date",
                            &mut doc,
                            &mut st,
                            &mut ui,
                            &mut dark,
                            &mut own_clip,
                            &mut running,
                            &mut pending_destructive,
                            &mut text,
                            &mut ed_font,
                            &surf,
                            &mut layout,
                        );
                        sync_title(&conn, &doc, &mut last_title);
                        need_repaint = true;
                        continue;
                    }

                    // Inline Bar Input Handling
                    if ui.focus != InputFocus::Editor {
                        let bar_mode = ui.bar_mode;
                        // The prefilled Go To number acts as a selection: the
                        // first edit replaces it.
                        let replace_prefill = bar_mode == BarMode::GoTo && ui.goto_prefilled;
                        let mut edited = false;
                        let active_buf: &mut String = match (ui.bar_mode, ui.focus) {
                            (BarMode::Find | BarMode::Replace, InputFocus::BarPrimary) => {
                                &mut ui.find_query
                            }
                            (BarMode::Replace, InputFocus::BarSecondary) => &mut ui.repl_query,
                            (BarMode::GoTo, _) => &mut ui.goto_input,
                            (BarMode::OpenPath | BarMode::SavePath, _) => &mut ui.path_input,
                            _ => &mut ui.find_query,
                        };
                        if ks == XK_ESCAPE {
                            ui.bar_mode = BarMode::None;
                            ui.focus = InputFocus::Editor;
                            pending_destructive = PendingDestructive::None;
                            layout_dirty = true;
                            need_repaint = true;
                        } else if ks == XK_TAB && ui.bar_mode == BarMode::Replace {
                            ui.focus = if ui.focus == InputFocus::BarPrimary {
                                InputFocus::BarSecondary
                            } else {
                                InputFocus::BarPrimary
                            };
                            need_repaint = true;
                        } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                            match ui.bar_mode {
                                BarMode::Find | BarMode::Replace => {
                                    let act = if shift {
                                        "edit_find_prev"
                                    } else {
                                        "edit_find_next"
                                    };
                                    execute_action(
                                        act,
                                        &mut doc,
                                        &mut st,
                                        &mut ui,
                                        &mut dark,
                                        &mut own_clip,
                                        &mut running,
                                        &mut pending_destructive,
                                        &mut text,
                                        &mut ed_font,
                                        &surf,
                                        &mut layout,
                                    );
                                }
                                BarMode::GoTo => {
                                    if let Ok(n) = ui.goto_input.trim().parse::<usize>() {
                                        if n >= 1 && n <= doc.lines.len() {
                                            doc.set_cursor(Pos::new(n - 1, 0), false);
                                            ensure_caret_visible(
                                                &mut ed_font,
                                                &doc,
                                                &st,
                                                &mut ui,
                                                &layout,
                                                scale,
                                            );
                                            ui.bar_mode = BarMode::None;
                                            ui.focus = InputFocus::Editor;
                                        }
                                    }
                                }
                                BarMode::OpenPath => {
                                    let p = PathBuf::from(ui.path_input.trim());
                                    if let Ok(d) = Document::load_file(&p, st.new_eol) {
                                        doc = d;
                                        ui.scroll_row = 0;
                                        ui.scroll_x = 0;
                                        ui.bar_mode = BarMode::None;
                                        ui.focus = InputFocus::Editor;
                                        sync_doc_mode_on_load(&doc, &st, &mut ui, false);
                                        sync_title(&conn, &doc, &mut last_title);
                                    }
                                }
                                BarMode::SavePath => {
                                    let p = PathBuf::from(ui.path_input.trim());
                                    match doc.save_to(&p) {
                                        Ok(()) => {
                                            ui.bar_mode = BarMode::None;
                                            ui.focus = InputFocus::Editor;
                                            ui.status_notice = Some(i18n::tr("Saved").to_string());
                                            sync_doc_mode_on_load(&doc, &st, &mut ui, true);
                                            sync_title(&conn, &doc, &mut last_title);
                                            let pend = pending_destructive;
                                            pending_destructive = PendingDestructive::None;
                                            finish_destructive(
                                                pend,
                                                &mut doc,
                                                &mut st,
                                                &mut ui,
                                                &mut running,
                                                &mut || {
                                                    pump_parent_expose(
                                                        &conn, win, gc, depth, &surf, &atoms,
                                                        &own_clip,
                                                    )
                                                },
                                            );
                                            sync_title(&conn, &doc, &mut last_title);
                                        }
                                        Err(e) => ui.status_notice = Some(e),
                                    }
                                }
                                BarMode::None => {}
                            }
                            layout_dirty = true;
                            need_repaint = true;
                        } else if ks == XK_BACKSPACE {
                            if replace_prefill {
                                active_buf.clear();
                            } else {
                                active_buf.pop();
                            }
                            edited = true;
                            need_repaint = true;
                        } else if ctrl && shortcut_char(ks) == 'v' {
                            if let Some(clip) = read_clipboard(&conn, win, &atoms, &own_clip) {
                                let first_line = clip.lines().next().unwrap_or("");
                                let add = ui::bar_input_filter(bar_mode, first_line);
                                if replace_prefill && !add.is_empty() {
                                    active_buf.clear();
                                }
                                edited = !add.is_empty();
                                active_buf.push_str(&add);
                                need_repaint = true;
                            }
                        } else if ctrl && shortcut_char(ks) == 'u' {
                            active_buf.clear();
                            edited = true;
                            need_repaint = true;
                        } else if !ctrl && !alt {
                            if let Some(ch) = decode_keypress_char(&conn, kp.detail, kp.state) {
                                let add = ui::bar_input_filter(bar_mode, &ch.to_string());
                                if !ch.is_control() && !add.is_empty() {
                                    if replace_prefill {
                                        active_buf.clear();
                                    }
                                    active_buf.push_str(&add);
                                    edited = true;
                                    need_repaint = true;
                                }
                            }
                        }
                        if edited {
                            ui.goto_prefilled = false;
                        }
                        continue;
                    }

                    // Editor Keyboard Handling
                    if ctrl && !alt {
                        let ch_low = shortcut_char(ks);
                        match (ch_low, shift, ks) {
                            ('a', false, _) => {
                                doc.select_all();
                                need_repaint = true;
                                continue;
                            }
                            ('c', false, _) | (_, false, XK_INSERT) => {
                                execute_action(
                                    "edit_copy",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                                continue;
                            }
                            ('x', false, _) => {
                                execute_action(
                                    "edit_cut",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                                sync_title(&conn, &doc, &mut last_title);
                                need_repaint = true;
                                continue;
                            }
                            ('v', false, _) => {
                                execute_action(
                                    "edit_paste",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                                sync_title(&conn, &doc, &mut last_title);
                                need_repaint = true;
                                continue;
                            }
                            ('z', false, _) => {
                                execute_action(
                                    "edit_undo",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                                sync_title(&conn, &doc, &mut last_title);
                                need_repaint = true;
                                continue;
                            }
                            ('y', false, _) | ('z', true, _) => {
                                execute_action(
                                    "edit_redo",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                                sync_title(&conn, &doc, &mut last_title);
                                need_repaint = true;
                                continue;
                            }
                            _ => {}
                        }
                    }

                    if shift && !ctrl && !alt && ks == XK_INSERT {
                        execute_action(
                            "edit_paste",
                            &mut doc,
                            &mut st,
                            &mut ui,
                            &mut dark,
                            &mut own_clip,
                            &mut running,
                            &mut pending_destructive,
                            &mut text,
                            &mut ed_font,
                            &surf,
                            &mut layout,
                        );
                        sync_title(&conn, &doc, &mut last_title);
                        need_repaint = true;
                        continue;
                    }

                    match ks {
                        XK_ESCAPE => {
                            if ui.bar_mode != BarMode::None {
                                ui.bar_mode = BarMode::None;
                                pending_destructive = PendingDestructive::None;
                                layout_dirty = true;
                                need_repaint = true;
                            }
                        }
                        XK_LEFT => {
                            if doc.has_selection() && !shift {
                                let (a, _) = doc.sel_range();
                                doc.set_cursor(a, false);
                            } else if ctrl {
                                let p = doc.word_left(doc.cur);
                                doc.set_cursor(p, shift);
                            } else {
                                let p = doc.char_left(doc.cur);
                                doc.set_cursor(p, shift);
                            }
                            doc.break_typing();
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            need_repaint = true;
                        }
                        XK_RIGHT => {
                            if doc.has_selection() && !shift {
                                let (_, b) = doc.sel_range();
                                doc.set_cursor(b, false);
                            } else if ctrl {
                                let p = doc.word_right(doc.cur);
                                doc.set_cursor(p, shift);
                            } else {
                                let p = doc.char_right(doc.cur);
                                doc.set_cursor(p, shift);
                            }
                            doc.break_typing();
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            need_repaint = true;
                        }
                        XK_UP | XK_DOWN => {
                            let dir = if ks == XK_UP { -1isize } else { 1isize };
                            if ctrl {
                                let max_s = layout.total_rows.saturating_sub(layout.visible_rows);
                                ui.scroll_row = if dir < 0 {
                                    ui.scroll_row.saturating_sub(1)
                                } else {
                                    (ui.scroll_row + 1).min(max_s)
                                };
                                need_repaint = true;
                            } else if !layout.visual_rows.is_empty() {
                                let want_x = doc.want_x.unwrap_or_else(|| {
                                    pos_to_xy(&mut ed_font, &doc, &st, &ui, &layout, scale, doc.cur)
                                        .0
                                });
                                let ridx = visual_row_of(&layout.visual_rows, doc.cur);
                                let next_r = if dir < 0 {
                                    ridx.saturating_sub(1)
                                } else {
                                    (ridx + 1).min(layout.visual_rows.len() - 1)
                                };
                                if next_r == ridx {
                                    let edge = if dir < 0 {
                                        Pos::new(0, 0)
                                    } else {
                                        doc.doc_end()
                                    };
                                    doc.set_cursor(edge, shift);
                                } else if let Some(p) = ui::row_col_at_window_x(
                                    &mut ed_font, &doc, &st, &ui, &layout, scale, next_r, want_x,
                                ) {
                                    doc.set_cursor(p, shift);
                                    doc.want_x = Some(want_x);
                                }
                                doc.break_typing();
                                ensure_caret_visible(
                                    &mut ed_font, &doc, &st, &mut ui, &layout, scale,
                                );
                                need_repaint = true;
                            }
                        }
                        XK_HOME => {
                            let target = if ctrl {
                                Some(Pos::new(0, 0))
                            } else {
                                let ridx = visual_row_of(&layout.visual_rows, doc.cur);
                                layout
                                    .visual_rows
                                    .get(ridx)
                                    .map(|vr| Pos::new(vr.line, vr.col_start))
                            };
                            if let Some(target) = target {
                                doc.set_cursor(target, shift);
                            }
                            doc.break_typing();
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            need_repaint = true;
                        }
                        XK_END => {
                            let target = if ctrl {
                                Some(doc.doc_end())
                            } else {
                                let ridx = visual_row_of(&layout.visual_rows, doc.cur);
                                layout.visual_rows.get(ridx).map(|vr| {
                                    Pos::new(vr.line, ui::row_caret_end(&layout.visual_rows, ridx))
                                })
                            };
                            if let Some(target) = target {
                                doc.set_cursor(target, shift);
                            }
                            doc.break_typing();
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            need_repaint = true;
                        }
                        XK_PAGE_UP | XK_PAGE_DOWN => {
                            if !layout.visual_rows.is_empty() {
                                let step = layout.visible_rows.saturating_sub(1).max(1);
                                let ridx = visual_row_of(&layout.visual_rows, doc.cur);
                                let next_r = if ks == XK_PAGE_UP {
                                    ridx.saturating_sub(step)
                                } else {
                                    (ridx + step).min(layout.visual_rows.len().saturating_sub(1))
                                };
                                if let Some(&vr) = layout.visual_rows.get(next_r) {
                                    let col = doc.cur.col.clamp(
                                        vr.col_start,
                                        ui::row_caret_end(&layout.visual_rows, next_r)
                                            .max(vr.col_start),
                                    );
                                    doc.set_cursor(Pos::new(vr.line, col), shift);
                                }
                                doc.break_typing();
                                ensure_caret_visible(
                                    &mut ed_font, &doc, &st, &mut ui, &layout, scale,
                                );
                                need_repaint = true;
                            }
                        }
                        XK_BACKSPACE => {
                            doc.backspace(ctrl);
                            refresh_layout(
                                &mut layout,
                                &mut text,
                                &mut ed_font,
                                &doc,
                                &st,
                                &ui,
                                win_w as i32,
                                win_h as i32,
                                scale,
                            );
                            layout_dirty = false;
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            sync_title(&conn, &doc, &mut last_title);
                            need_repaint = true;
                        }
                        XK_DELETE => {
                            if shift && !ctrl {
                                execute_action(
                                    "edit_cut",
                                    &mut doc,
                                    &mut st,
                                    &mut ui,
                                    &mut dark,
                                    &mut own_clip,
                                    &mut running,
                                    &mut pending_destructive,
                                    &mut text,
                                    &mut ed_font,
                                    &surf,
                                    &mut layout,
                                );
                            } else {
                                doc.delete_forward(ctrl);
                            }
                            refresh_layout(
                                &mut layout,
                                &mut text,
                                &mut ed_font,
                                &doc,
                                &st,
                                &ui,
                                win_w as i32,
                                win_h as i32,
                                scale,
                            );
                            layout_dirty = false;
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            sync_title(&conn, &doc, &mut last_title);
                            need_repaint = true;
                        }
                        XK_RETURN | XK_KP_ENTER => {
                            doc.insert_text("\n", TypingKind::Other);
                            refresh_layout(
                                &mut layout,
                                &mut text,
                                &mut ed_font,
                                &doc,
                                &st,
                                &ui,
                                win_w as i32,
                                win_h as i32,
                                scale,
                            );
                            layout_dirty = false;
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            sync_title(&conn, &doc, &mut last_title);
                            need_repaint = true;
                        }
                        XK_TAB if !ctrl && !alt => {
                            doc.insert_text("\t", TypingKind::Type);
                            layout_dirty = true;
                            ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                            sync_title(&conn, &doc, &mut last_title);
                            need_repaint = true;
                        }
                        _ if !ctrl && !alt => {
                            if let Some(ch) = decode_keypress_char(&conn, kp.detail, kp.state) {
                                if !ch.is_control() {
                                    let mut buf = [0u8; 4];
                                    let s = ch.encode_utf8(&mut buf);
                                    doc.insert_text(s, TypingKind::Type);
                                    layout_dirty = true;
                                    ensure_caret_visible(
                                        &mut ed_font,
                                        &doc,
                                        &st,
                                        &mut ui,
                                        &layout,
                                        scale,
                                    );
                                    sync_title(&conn, &doc, &mut last_title);
                                    need_repaint = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if scale_cell.get() != scale {
            repaint_carry = need_repaint;
            continue;
        }

        // 2. Debounced geometry persistence on move/resize
        if let Some(since) = geom_dirty_since {
            if since.elapsed() >= Duration::from_millis(500) {
                geom_dirty_since = None;
                let max_now = is_maximized(&conn, win, &atoms);
                save_window_geometry(&mut st, last_normal_geom, last_normal_scale, max_now);
            }
        }

        // 2b. Periodic crash-safe unsaved session snapshot (debounced 1.5s)
        saver.tick(&doc, st.restore_unsaved);

        // 3. Service optional opt-in test control socket (for automated live X11 xtest checks)
        let mut did_x11_reply = false;
        let mut deferred_actions: Vec<String> = Vec::new();
        if let Some(ref listener) = test_listener {
            while let Ok((stream, _)) = listener.accept() {
                did_x11_reply = true;
                let (changed, def_act) = handle_test_client(
                    stream,
                    &conn,
                    win,
                    root,
                    gc,
                    depth,
                    &atoms,
                    &cursors,
                    scale,
                    accent_cell.get(),
                    &mut surf,
                    &mut text,
                    &mut ed_font,
                    &mut doc,
                    &mut st,
                    &mut ui,
                    &mut dark,
                    &mut layout,
                    &mut running,
                );
                if changed {
                    need_repaint = true;
                }
                if let Some(act) = def_act {
                    deferred_actions.push(act);
                }
            }
        }
        for act in deferred_actions {
            execute_action(
                &act,
                &mut doc,
                &mut st,
                &mut ui,
                &mut dark,
                &mut own_clip,
                &mut running,
                &mut pending_destructive,
                &mut text,
                &mut ed_font,
                &surf,
                &mut layout,
            );
            sync_title(&conn, &doc, &mut last_title);
            need_repaint = true;
        }

        // 4. Caret blink (530ms, only while focused and not dragging)
        if has_focus && drag == DragMode::None && last_blink.elapsed() >= Duration::from_millis(530)
        {
            ui.caret_visible = !ui.caret_visible;
            last_blink = Instant::now();
            need_repaint = true;
        }

        // 5. Atomic MIT-SHM repaint + sync present (ONLY when dirty!)
        if need_repaint && running {
            layout = render_frame(
                &mut surf,
                &mut text,
                &mut ed_font,
                &doc,
                &st,
                &ui,
                scale,
                dark,
                accent_cell.get(),
            );
            layout_dirty = false;
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
            continue;
        }
        if did_x11_reply && running {
            continue;
        }
        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // 6. Sleep until X11 / test socket activity, a signal, or the next real deadline
        //    (caret blink while focused, geometry debounce, session snapshot). With nothing
        //    pending the loop sleeps without a timeout: 0 wakeups while idle and unfocused.
        if let Ok(Some(ev)) = conn.poll_for_event() {
            // x11rb read this event into its own queue during a reply wait after the drain:
            // the socket is quiet now, so poll() would not report it.
            carry_ev = Some(ev);
            continue;
        }
        let blink_due = (has_focus && drag == DragMode::None)
            .then(|| Duration::from_millis(530).saturating_sub(last_blink.elapsed()));
        let geom_due =
            geom_dirty_since.map(|t| Duration::from_millis(500).saturating_sub(t.elapsed()));
        let snap_due = saver.pending_in(&doc, st.restore_unsaved);
        let deadline = [blink_due, geom_due, snap_due].into_iter().flatten().min();
        sleep_until_ready_with(xfd, tfd, wfd, deadline, true);
    }

    // Session persistence on exit:
    // - On signal/crash (STOP == true): flush dirty buffer so next startup recovers it.
    // - On clean exit with keep_on_close: already saved as closed=true.
    // - On clean exit without keep_on_close (saved or Don't Save): delete session entry.
    if !opts.standalone && opts.shot.is_none() && opts.test_sock.is_none() {
        if STOP.load(Ordering::SeqCst) && st.restore_unsaved && doc.is_modified() {
            let _ = session::save_snapshot(&sess_dir, &session_id, &doc, true);
        } else if !(st.restore_unsaved && st.keep_on_close && doc.is_modified()) && saver.has_entry {
            session::remove_entry(&sess_dir, &session_id);
        }
    }

    // Persist final outer window geometry cleanly on exit
    let max_final = is_maximized(&conn, win, &atoms);
    if !max_final {
        let (ox, oy) = outer_window_origin(&conn, win, root, &atoms);
        last_normal_geom = (ox, oy, win_w, win_h);
        last_normal_scale = scale_cell.get();
    }
    save_window_geometry(&mut st, last_normal_geom, last_normal_scale, max_final);

    if let Some(ref sp) = opts.test_sock {
        let _ = std::fs::remove_file(sp);
    }
    if !opts.standalone {
        unregister_pid();
    }
    cursors.release(&conn);
    surf.release(&conn);
    0
}

#[allow(clippy::too_many_arguments)]
fn handle_test_client(
    mut stream: UnixStream,
    conn: &RustConnection,
    win: Window,
    root: Window,
    gc: u32,
    depth: u8,
    atoms: &X11Atoms,
    cursors: &CursorSet,
    scale: f32,
    accent: (u8, u8, u8),
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ed_font: &mut EditorFont,
    doc: &mut Document,
    st: &mut NotepadSettings,
    ui: &mut UiState,
    dark: &mut bool,
    layout: &mut FrameLayout,
    running: &mut bool,
) -> (bool, Option<String>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut line = String::new();
    let mut br = BufReader::new(&stream);
    if br.read_line(&mut line).is_err() {
        return (false, None);
    }
    let cmd = line.trim();
    let mut changed = false;
    let mut deferred_action = None;

    let reply = if cmd == "PING" {
        "PONG".to_string()
    } else if cmd == "QUIT" {
        *running = false;
        "OK".to_string()
    } else if let Some(rest) = cmd.strip_prefix("ACTION ") {
        deferred_action = Some(rest.trim().to_string());
        "OK".to_string()
    } else if cmd == "STATE" {
        let (rx, ry) = window_root_origin(conn, win, root);
        let (ox, oy) = outer_window_origin(conn, win, root, atoms);
        let rect_json = |r: crate::ui::Rect| {
            json!({
                "x": r.x,
                "y": r.y,
                "w": r.w,
                "h": r.h,
                "root_cx": rx + r.x + r.w / 2,
                "root_cy": ry + r.y + r.h / 2,
            })
        };
        let code_on = ui.code_mode || st.super_mode;
        let menu_json: Vec<Value> = layout
            .menu_rects
            .iter()
            .enumerate()
            .map(|(i, r)| {
                json!({
                    "name": TOP_MENUS[i],
                    "x": r.x, "y": r.y, "w": r.w, "h": r.h,
                    "root_cx": rx + r.x + r.w / 2,
                    "root_cy": ry + r.y + r.h / 2,
                })
            })
            .collect();
        let mut state_map = match json!({
            "cur_line": doc.cur.line + 1,
            "cur_col": doc.cur.col + 1,
            "anc_line": doc.anc.line + 1,
            "anc_col": doc.anc.col + 1,
            "selected_text": doc.selected_text(),
            "modified": doc.is_modified(),
            "lines": doc.lines,
            "line_count": doc.lines.len(),
            "scroll_row": ui.scroll_row,
            "scroll_x": ui.scroll_x,
            "bar_mode": format!("{:?}", ui.bar_mode),
            "find_query": ui.find_query,
            "find_matches": doc.count_matches(&ui.find_query, ui.match_case),
            "dark": *dark,
            "zoom": st.zoom,
            "word_wrap": st.wrap,
            "statusbar": st.statusbar,
            "font_family": ed_font.current_family(),
            "font_style": ed_font.current_style(),
            "font_pt": st.font_pt,
            "font_file": ed_font.current_file().map(|p| p.to_string_lossy().into_owned()),
            "has_themed_ibeam": cursors.has_themed_ibeam(),
            "cursor_size_px": cursors.loaded_size_px(),
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let extra = json!({
            "super_mode": code_on,
            "code_mode": code_on,
            "md_preview": ui.md_preview,
            "lang": doc.detected_lang_name(),
            "status_notice": ui.status_notice,
            "gutter_w": layout.gutter_w,
            "text_x0": layout.text_x0,
            "preview_scroll_px": ui.preview_scroll_px,
            "preview_max_scroll": layout.preview_max_scroll,
            "plain_pill_rect": layout.plain_pill_rect.map(rect_json),
            "code_pill_rect": layout.code_pill_rect.map(rect_json),
            "mode_toggle_rect": layout.mode_toggle_rect.map(rect_json),
            "preview_pill_rect": layout.preview_pill_rect.map(rect_json),
            "preview_rect": layout.preview_rect.map(rect_json),
            "win_root_x": rx,
            "win_root_y": ry,
            "outer_x": ox,
            "outer_y": oy,
            "win_w": surf.width(),
            "win_h": surf.height(),
            "editor_rect": {"x": layout.editor_rect.x, "y": layout.editor_rect.y, "w": layout.editor_rect.w, "h": layout.editor_rect.h},
            "row_h": layout.row_h,
            "menu_rects": menu_json,
        });
        if let Value::Object(em) = extra {
            state_map.extend(em);
        }
        Value::Object(state_map).to_string()
    } else if let Some(rest) = cmd.strip_prefix("POS_XY ") {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() == 2 {
            let l = parts[0].parse::<usize>().unwrap_or(1).saturating_sub(1);
            let c = parts[1].parse::<usize>().unwrap_or(1).saturating_sub(1);
            let (wx, wy) = pos_to_xy(ed_font, doc, st, ui, layout, scale, Pos::new(l, c));
            let (rx, ry) = window_root_origin(conn, win, root);
            json!({
                "win_x": wx,
                "win_y": wy + layout.row_h / 2,
                "root_x": rx + wx,
                "root_y": ry + wy + layout.row_h / 2,
            })
            .to_string()
        } else {
            "ERR".to_string()
        }
    } else if let Some(rest) = cmd.strip_prefix("THEME ") {
        let mode = rest.trim().to_ascii_lowercase();
        if matches!(mode.as_str(), "light" | "dark") {
            st.theme = mode;
            *dark = st.effective_dark();
            changed = true;
            "OK".to_string()
        } else {
            "ERR".to_string()
        }
    } else if let Some(rest) = cmd.strip_prefix("FIND ") {
        ui.bar_mode = BarMode::Find;
        ui.find_query = rest.to_string();
        if let Some((a, b)) =
            doc.find(&ui.find_query, ui.match_case, true, true, Some(Pos::new(0, 0)))
        {
            doc.select(a, b);
        }
        changed = true;
        "OK".to_string()
    } else if let Some(rest) = cmd.strip_prefix("SHOT ") {
        *layout = render_frame(surf, text, ed_font, doc, st, ui, scale, *dark, accent);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
        match surf.save_png(Path::new(rest.trim())) {
            Ok(()) => "OK".to_string(),
            Err(e) => format!("ERR {e}"),
        }
    } else {
        "ERR unknown".to_string()
    };

    let _ = writeln!(stream, "{reply}");
    (changed, deferred_action)
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-notepad-rs 1.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: nfua-notepad-rs [FILES...] [--standalone] [--theme light|dark] [--shot PNG]\n\
             Control: --status | --keys [--json] | --get KEY | --set KEY=VALUE | --quit"
        );
        return;
    }
    if let Some(code) = try_cli(&args) {
        std::process::exit(code);
    }
    let opts = parse_launch_opts(&args);
    std::process::exit(run_notepad(opts));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scale change handler never drops the event that brought the new scale: a ConfigureNotify
    /// (a WM that pushes no per-window scale) is handled again at the new scale, with its size.
    #[test]
    fn a_scale_change_keeps_the_configure_notify_that_brought_it() {
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let block = code.split("if let Some(ch) = win_scale.on_event(&conn, &ev) {").nth(1).unwrap();
        let block = &block[..block.find("break;").unwrap()];
        assert!(block.contains("if matches!(ev, Event::ConfigureNotify(_)) {\n                    carry_ev = Some(ev);"), "{block}");
    }

    /// What is saved is the normal rect with the scale it was measured at, not the current scale
    /// (maximized on a 200 % monitor, moved to a 100 % one: the saved size must not double).
    #[test]
    fn the_normal_rect_is_saved_with_its_own_scale() {
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert_eq!(code.matches("save_window_geometry(&mut st, last_normal_geom, last_normal_scale,").count(), 2);
        let f = code.split("let save_window_geometry = |").nth(1).unwrap();
        let f = &f[..f.find("};").unwrap()];
        assert!(!f.contains("scale_cell"), "the current scale is never used for the saved size: {f}");
        assert_eq!(code.matches("last_normal_scale = scale_cell.get();").count(), 2);
    }
    use crate::doc::{Document, Eol, Pos, TypingKind};
    use std::sync::Mutex;

    pub(crate) static LOCALE_TEST_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) struct LocaleTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev: String,
    }

    impl LocaleTestGuard {
        pub(crate) fn set(locale: &str) -> Self {
            let lock = LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = i18n::active_locale();
            i18n::set_active_locale(locale).expect("valid test locale");
            Self { _lock: lock, prev }
        }
    }

    impl Drop for LocaleTestGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev);
        }
    }

    #[test]
    fn status_position_stays_ln_col_in_english() {
        let _guard = LocaleTestGuard::set("en");
        assert_eq!(ui::status_position_text(Pos::new(0, 0)), "Ln 1, Col 1");
    }

    #[test]
    fn test_uk_i18n_menus_doc_and_bars() {
        let _guard = LocaleTestGuard::set("uk");
        let doc = Document::new_empty(Eol::Lf);
        assert_ne!(doc.title_name(), "Untitled");
        assert_eq!(ui::status_position_text(Pos::new(2, 6)), "Рядок 3, стовпець 7");
        assert!(doc.window_title().ends_with(i18n::tr("Notepad")));

        let st = NotepadSettings::default();
        for idx in 0..5 {
            let items = build_top_menu(idx, &doc, &st, true, false, true);
            assert!(!items.is_empty(), "menu {idx} should not be empty");
        }
        let file_items = build_top_menu(0, &doc, &st, false, false, false);
        let labels: Vec<&str> = file_items
            .iter()
            .filter_map(|m| match m {
                nfua_common_rs::context_menu::MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_ne!(labels[0], "New");
        assert_ne!(labels[2], "Open...");
        assert_ne!(labels[3], "Save");
        assert_ne!(labels[4], "Save As...");
        assert_ne!(labels[7], "Exit");

        let edit_items = build_top_menu(1, &doc, &st, false, false, false);
        let fmt_json = edit_items
            .iter()
            .find_map(|m| match m {
                nfua_common_rs::context_menu::MenuItem::Action { id, label, .. }
                    if id == "edit_format_json" =>
                {
                    Some(label.as_str())
                }
                _ => None,
            })
            .expect("Format JSON menu item");
        assert_ne!(fmt_json, "Format JSON");

        let view_items = build_top_menu(
            3,
            &Document::from_str("# Md", Some(PathBuf::from("a.md"))),
            &st,
            true,
            false,
            false,
        );
        let md_prev = view_items
            .iter()
            .find_map(|m| match m {
                nfua_common_rs::context_menu::MenuItem::Action { id, label, .. }
                    if id == "view_md_preview" =>
                {
                    Some(label.as_str())
                }
                _ => None,
            })
            .expect("Markdown Preview menu item");
        assert_ne!(md_prev, "Markdown Preview");

        for phrase in [
            "File", "Edit", "Format", "View", "Help",
            "Find what:", "Find Next", "Previous", "Match case", "Wrap around",
            "Replace:", "Replace All", "Line number:", "Go To",
            "Plain", "Code", "Format JSON", "Markdown Preview",
            "About Notepad", "Page Setup", "Font", "Don't Save",
        ] {
            assert_ne!(
                i18n::tr(phrase),
                phrase,
                "expected Ukrainian translation for {phrase:?}"
            );
        }
    }

    #[test]
    fn shortcut_char_ignores_function_keysyms() {
        // Truncated to u8 these read as P / Q / S / V / W: Ctrl+Home printed,
        // Ctrl+Left quit, Ctrl+Right saved, Ctrl+Page Down pasted.
        for ks in [
            XK_HOME, XK_LEFT, XK_UP, XK_RIGHT, XK_DOWN, XK_PAGE_UP, XK_PAGE_DOWN, XK_END,
            XK_DELETE, XK_INSERT, XK_BACKSPACE, XK_RETURN, XK_TAB, XK_KP_ADD, XK_KP_SUBTRACT,
            0xffc2, // F5
            0x06c6, // Cyrillic_ef: no Latin shortcut either
        ] {
            assert_eq!(shortcut_char(ks), '\0', "keysym {ks:#x}");
        }
        assert_eq!(shortcut_char('s' as u32), 's');
        assert_eq!(shortcut_char('S' as u32), 's');
        assert_eq!(shortcut_char('=' as u32), '=');
        assert_eq!(shortcut_char('0' as u32), '0');
    }

    #[test]
    fn external_dialog_runner_keeps_pumping_and_returns_stdout() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 0.2; echo /tmp/picked.txt");
        let mut pumps = 0u32;
        let (ok, out) = run_pumping(cmd, &mut || pumps += 1).expect("sh starts");
        assert!(ok);
        assert_eq!(out.trim(), "/tmp/picked.txt");
        // The parent window was serviced while the dialog was open.
        assert!(pumps >= 3, "pumped only {pumps} times");

        let mut cancel = Command::new("sh");
        cancel.arg("-c").arg("exit 1");
        let (ok, out) = run_pumping(cancel, &mut || {}).expect("sh starts");
        assert!(!ok);
        assert!(out.is_empty());

        let missing = Command::new("/nonexistent/nfua-file-chooser");
        assert!(run_pumping(missing, &mut || {}).is_none());
    }

    #[test]
    fn test_document_utf8_cyrillic_selection_replace_and_undo() {
        let mut doc = Document::from_str("Line one\nПривіт Київ — є і ї ґ!\nLine three", None);
        doc.select(Pos::new(1, 7), Pos::new(1, 11));
        assert_eq!(doc.selected_text(), "Київ");
        doc.insert_text("NFUA", TypingKind::Other);
        assert_eq!(doc.lines[1], "Привіт NFUA — є і ї ґ!");
        assert!(doc.is_modified());
        assert!(doc.undo());
        assert_eq!(doc.lines[1], "Привіт Київ — є і ї ґ!");
        assert!(!doc.is_modified());
        assert!(doc.redo());
        assert_eq!(doc.lines[1], "Привіт NFUA — є і ї ґ!");
    }

    #[test]
    fn test_document_word_and_line_selection() {
        let doc = Document::from_str("hello world_123  Привіт!", None);
        let (a, b) = doc.word_at(Pos::new(0, 8));
        assert_eq!(doc.text_range(a, b), "world_123");
        let (ca, cb) = doc.word_at(Pos::new(0, 19));
        assert_eq!(doc.text_range(ca, cb), "Привіт");
        let (la, lb) = doc.line_range(0);
        assert_eq!(doc.text_range(la, lb), "hello world_123  Привіт!");
    }

    #[test]
    fn test_find_and_replace_case_insensitive_cyrillic() {
        let mut doc = Document::from_str("Alpha київ beta\nКИЇВ gamma alpha", None);
        assert_eq!(doc.count_matches("київ", false), 2);
        assert_eq!(doc.count_matches("київ", true), 1);
        let hit = doc
            .find("київ", false, true, true, Some(Pos::new(0, 0)))
            .unwrap();
        assert_eq!(hit, (Pos::new(0, 6), Pos::new(0, 10)));
        let n = doc.replace_all("київ", "Україна", false);
        assert_eq!(n, 2);
        assert_eq!(doc.lines[0], "Alpha Україна beta");
        assert_eq!(doc.lines[1], "Україна gamma alpha");
    }

    #[test]
    fn test_eol_detection_and_atomic_roundtrip() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-np-ut-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("crlf.txt");
        std::fs::write(&file, b"one\r\ntwo\r\nthree").unwrap();
        let mut doc = Document::load_file(&file, Eol::Lf).unwrap();
        assert_eq!(doc.default_eol, Eol::CrLf);
        assert_eq!(doc.lines.len(), 3);
        doc.set_cursor(Pos::new(1, 3), false);
        doc.insert_text("!", TypingKind::Type);
        doc.save_to(&file).unwrap();
        let raw = std::fs::read(&file).unwrap();
        assert_eq!(raw, b"one\r\ntwo!\r\nthree");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_theme_reload_updates_dark_and_accent() {
        use nfua_common_rs::theme::{ThemeMode, ThemeSnapshot};
        let snap = |mode: ThemeMode, accent: &str| ThemeSnapshot {
            apps_mode: mode,
            shell_mode: mode,
            accent: accent.into(),
            font_smoothing: FontSmoothing::Off,
        };
        let mut st = NotepadSettings {
            theme: "follow".into(),
            ..Default::default()
        };
        let mut dark = true;
        let accent = std::cell::Cell::new((0, 120, 215));
        // Dark -> Light + new accent: both follow and a repaint is requested.
        assert!(apply_live_theme(&st, &snap(ThemeMode::Light, "#e81123"), &mut dark, &accent));
        assert!(!dark);
        assert_eq!(accent.get(), (0xe8, 0x11, 0x23));
        // Same theme again: no repaint.
        assert!(!apply_live_theme(&st, &snap(ThemeMode::Light, "#e81123"), &mut dark, &accent));
        // A pinned Notepad theme ignores the shell mode but still follows the accent.
        st.theme = "dark".into();
        dark = true;
        assert!(apply_live_theme(&st, &snap(ThemeMode::Light, "#107c10"), &mut dark, &accent));
        assert!(dark);
        assert_eq!(accent.get(), (0x10, 0x7c, 0x10));
    }

    #[test]
    fn sleep_until_ready_wakes_on_fd_and_deadline_only() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Deadline: returns after ~it, not at once and not much later.
        let t = Instant::now();
        sleep_until_ready(fds[0], -1, Some(Duration::from_millis(60)), true);
        let el = t.elapsed();
        assert!(el >= Duration::from_millis(55) && el < Duration::from_secs(2), "{el:?}");
        // Zero deadline never spins forever and never blocks.
        let t = Instant::now();
        sleep_until_ready(fds[0], -1, Some(Duration::ZERO), true);
        assert!(t.elapsed() < Duration::from_millis(500));
        // Readable fd with no deadline: wakes at once.
        assert_eq!(unsafe { libc::write(fds[1], b"x".as_ptr().cast(), 1) }, 1);
        let t = Instant::now();
        sleep_until_ready(-1, fds[0], None, false);
        assert!(t.elapsed() < Duration::from_millis(500));
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn test_keysym_cyrillic_and_latin_decoding() {
        use x11_util::decode_keysyms_char as dec;
        const G2: u16 = 1 << 13;
        // One keycode, us,ua columns: a A ф Ф (+ AltGr level 3/4 for group 1: ä Ä).
        let key = || vec![0x0061, 0x0041, 0x06c6, 0x06e6, 0x00e4, 0x00c4, 0, 0];
        assert_eq!(dec(38, 8, key(), 0), Some('a'));
        assert_eq!(dec(38, 8, key(), 1), Some('A')); // Shift
        assert_eq!(dec(38, 8, key(), 2), Some('A')); // Caps Lock
        assert_eq!(dec(38, 8, key(), 3), Some('a')); // Shift + Caps Lock
        assert_eq!(dec(38, 8, key(), G2), Some('ф'));
        assert_eq!(dec(38, 8, key(), G2 | 1), Some('Ф'));
        assert_eq!(dec(38, 8, key(), 1 << 7), Some('ä')); // AltGr (Mod5)
        // Ukrainian letters on their legacy keysyms.
        for (ks, ch) in [(0x06a4, 'є'), (0x06a6, 'і'), (0x06a7, 'ї'), (0x06ad, 'ґ'), (0x06e1, 'А')] {
            assert_eq!(dec(10, 2, vec![ks, 0], 0), Some(ch));
        }
        // Legacy keysyms of letters outside the Ukrainian alphabet are not text.
        for ks in [0x06a3u32, 0x06d9, 0x06dc, 0x06df, 0x06f9] {
            assert_eq!(dec(10, 2, vec![ks, 0], 0), None, "keysym {ks:#x}");
        }
        // Function keys / control code points / malformed or empty mappings never print.
        assert_eq!(dec(10, 2, vec![0xff50, 0], 0), None); // Home
        assert_eq!(dec(10, 2, vec![0x0100_000a, 0], 0), None); // Unicode LF
        assert_eq!(dec(10, 0, vec![], 0), None);
        assert_eq!(dec(10, 4, vec![0x61], G2 | 1), Some('A')); // truncated reply
    }

    #[test]
    fn test_cyrillic_and_legacy_encodings_roundtrip_and_autodetect() {
        let uk = "Привіт, Україно! Київ є вільним містом з гарною історією та культурою.";
        // Ukrainian text without і / ї / є / ґ: encodable in CP866 and KOI8-R too.
        let common = "Добрий ранок! Ми разом робимо чудову справу для нашого народу.";
        let west = "Bonjour café résumé naïve über München — 2026";
        let ce = "Příliš žluťoučký kůň úpěl ďábelské ódy";

        for &enc in Encoding::ALL {
            assert_eq!(Encoding::from_key(enc.key()), Some(enc));
            assert!(!enc.short_label().is_empty());
            assert!(!enc.menu_label().is_empty());
        }
        for (enc, sample) in [
            (Encoding::Utf8Bom, uk),
            (Encoding::Utf16Le, uk),
            (Encoding::Utf16Be, uk),
            (Encoding::Utf32Le, uk),
            (Encoding::Utf32Be, uk),
            (Encoding::Cp1251, uk),
            (Encoding::Koi8U, uk),
            (Encoding::Cp866, common),
            (Encoding::Cp1125, uk),
        ] {
            let encoded = crate::doc::encode_bytes(sample, enc);
            let (detected, decoded) = crate::doc::decode_bytes(&encoded);
            assert_eq!(decoded, sample, "decoded mismatch for {enc:?} (detected {detected:?})");
            assert_eq!(detected, enc, "auto-detection mismatch for {enc:?}");
        }

        for &enc in Encoding::ALL {
            assert_eq!(Encoding::from_key(enc.key()), Some(enc));
            assert!(!enc.short_label().is_empty());
            assert!(!enc.menu_label().is_empty());
        }
        for (enc, sample) in [
            (Encoding::Koi8R, common),
            (Encoding::Iso8859_5, uk),
            (Encoding::Cp1252, west),
            (Encoding::Cp1250, ce),
            (Encoding::Latin1, "café résumé"),
        ] {
            let encoded = crate::doc::encode_bytes(sample, enc);
            let decoded = crate::doc::decode_with(&encoded, enc);
            assert_eq!(decoded, sample, "roundtrip mismatch for {enc:?}");
        }
    }

    #[test]
    fn snapshot_before_menu_has_the_text_typed_just_now() {
        let dir = env::temp_dir().join(format!("nfua-np-menu-ut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sid = session::new_session_id();
        let mut saver = session::SessionSaver::new(true, dir.clone(), sid.clone(), false);
        let saved = || {
            session::list_entries(&dir).first().map(|e| e.load_text().unwrap())
        };

        let mut doc = Document::new_empty(Eol::Lf);
        assert!(!saver.save_now(&doc, true), "nothing typed, nothing to save");
        assert_eq!(saver.pending_in(&doc, true), None, "idle: no wakeup needed");
        doc.lines = vec!["H".into()];
        doc.mark_unsaved();
        assert!(saver.save_now(&doc, true));
        assert_eq!(saver.pending_in(&doc, true), None, "snapshot is current");
        doc.lines = vec!["Hello recovery test sentence".into()];
        // The main loop must wake for the debounced snapshot (it sleeps without a timeout).
        let due = saver.pending_in(&doc, true).expect("snapshot pending");
        assert!(due <= Duration::from_millis(1500));
        assert_eq!(saver.pending_in(&doc, false), None, "turned off: nothing pending");
        // Within the 1.5 s debounce the normal tick still holds only the old text ...
        saver.tick(&doc, true);
        assert_eq!(saved().as_deref(), Some("H"));
        // ... the snapshot taken before a menu opens does not wait.
        assert!(saver.save_now(&doc, true));
        assert_eq!(saver.pending_in(&doc, true), None);
        assert!(saver.has_entry);
        assert_eq!(saved().as_deref(), Some("Hello recovery test sentence"));

        // Turned off by the user: not saved, and the entry goes away.
        assert!(!saver.save_now(&doc, false));
        saver.tick(&doc, false);
        assert!(!saver.has_entry && saved().is_none());
        let mut off = session::SessionSaver::new(false, dir.clone(), sid, false);
        assert!(!off.save_now(&doc, true), "stand-alone windows never save");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_click_is_outside_every_menu_and_no_real_button() {
        let ev = outside_click(7);
        assert_eq!((ev.response_type, ev.detail, ev.event), (BUTTON_PRESS_EVENT, 0, 7));
        assert!(ev.root_x < 0 && ev.root_y < 0);
    }

    #[test]
    fn test_session_persistence_orphan_restore_and_discard() {
        let dir = env::temp_dir().join(format!("nfua-np-sess-ut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut doc = Document::from_str("Unsaved draft line 1\nПривіт сесія!", None);
        doc.set_cursor(Pos::new(1, 5), false);
        doc.mark_unsaved();
        let sid = session::new_session_id();
        session::save_snapshot(&dir, &sid, &doc, true).unwrap();

        let mut orphans = session::find_orphans(&dir);
        assert_eq!(orphans.len(), 1);
        let restored = orphans[0].to_document().unwrap();
        assert_eq!(restored.lines, doc.lines);
        assert_eq!(restored.cur, Pos::new(1, 5));
        assert!(restored.is_modified());

        session::claim_entry(&mut orphans[0]).unwrap();
        assert_eq!(session::find_orphans(&dir).len(), 0);

        let sid2 = session::new_session_id();
        session::save_snapshot(&dir, &sid2, &doc, true).unwrap();
        assert_eq!(session::discard_orphans(&dir), 1);
        assert_eq!(session::find_orphans(&dir).len(), 0);

        session::remove_entry(&dir, &sid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_page_setup_header_footer_and_paginated_pdf() {
        let (l, c, r) = crate::settings::expand_header_footer("&l&f&cPage &p&rA&&B", "notes.txt", 3);
        assert_eq!(l, "notes.txt");
        assert_eq!(c, "Page 3");
        assert_eq!(r, "A&B");

        let mut text = String::new();
        for i in 1..=90 {
            text.push_str(&format!("Line {i}: sample printable text for pagination check.\n"));
        }
        let doc = Document::from_str(&text, Some(PathBuf::from("report.txt")));
        let page = crate::settings::PageSetup {
            landscape: true,
            ..Default::default()
        };
        let (pdf, pages) = crate::dialogs::generate_document_pdf(&doc, &page, 11.0);
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        assert!(pages >= 2, "expected multi-page PDF, got {pages}");
        let body = String::from_utf8_lossy(&pdf);
        assert!(body.contains("/Count "));
        assert!(body.contains("Page 1"));
    }

    #[test]
    fn test_json_pretty_print_undo_and_invalid_safety_in_document() {
        let mut doc = Document::from_str(
            r#"{"z":2,"a":[1,true,"Привіт"]}"#,
            Some(PathBuf::from("data.json")),
        );
        assert_eq!(doc.detected_lang_name(), "JSON");
        assert!(doc.is_explicit_code_file());
        assert_eq!(doc.format_json_in_place(), Ok(true));
        assert!(doc.lines.len() >= 6);
        assert!(doc.lines.iter().any(|l| l == "  \"a\": ["));
        assert!(doc.is_modified());
        assert_eq!(doc.format_json_in_place(), Ok(false));

        assert!(doc.undo());
        assert_eq!(doc.lines, vec![r#"{"z":2,"a":[1,true,"Привіт"]}"#]);

        let mut bad = Document::from_str("{\"broken\": [1, }", Some(PathBuf::from("bad.json")));
        let orig = bad.lines.clone();
        let err = bad.format_json_in_place().expect_err("invalid json fails");
        assert!(err.starts_with("Invalid JSON (Ln "), "{err}");
        assert_eq!(bad.lines, orig, "invalid JSON must never modify document");
    }

    #[test]
    fn test_code_mode_settings_and_doc_load_behavior() {
        let mut st = NotepadSettings::default();
        assert_eq!(st.code_mode, CodeModePref::Plain);
        assert!(!st.initial_code_mode(false));
        assert!(!st.initial_code_mode(true));

        let mut ui = UiState::default();
        let txt_doc = Document::from_str("hello world", Some(PathBuf::from("notes.txt")));
        sync_doc_mode_on_load(&txt_doc, &st, &mut ui, false);
        assert!(!ui.code_mode);
        assert!(ui.status_notice.is_none());

        let rs_doc = Document::from_str("fn main() {}", Some(PathBuf::from("main.rs")));
        sync_doc_mode_on_load(&rs_doc, &st, &mut ui, false);
        assert!(!ui.code_mode, "Plain preference does not force Code mode on launch");
        assert!(
            ui.status_notice
                .as_deref()
                .is_some_and(|s| s.contains("Rust detected")),
            "{:?}",
            ui.status_notice
        );

        st.code_mode = CodeModePref::Auto;
        sync_doc_mode_on_load(&txt_doc, &st, &mut ui, false);
        assert!(!ui.code_mode, "Auto keeps .txt clutter-free");
        sync_doc_mode_on_load(&rs_doc, &st, &mut ui, false);
        assert!(ui.code_mode, "Auto enables Code mode for .rs");

        ui.md_preview = true;
        set_code_mode(false, &mut st, &mut ui, true);
        assert!(!ui.code_mode);
        assert!(!st.super_mode);
        assert_eq!(st.code_mode, CodeModePref::Plain);
        assert!(!ui.md_preview, "returning to Plain closes Markdown preview");

        set_code_mode(true, &mut st, &mut ui, true);
        assert!(ui.code_mode);
        assert!(st.super_mode);
        assert_eq!(st.code_mode, CodeModePref::Code);
    }

    #[test]
    fn test_atomic_write_preserves_0600_mode_and_load_rejects_fifo() {
        use std::os::unix::fs::PermissionsExt;

        let dir = env::temp_dir().join(format!("nfua-np-sec-doc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Existing file with 0600 (like ~/.ssh/id_ed25519) preserves 0600 on save, leaves no .nptmp
        let key_path = dir.join("id_ed25519");
        std::fs::write(&key_path, b"SECRET_KEY_V1\n").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut doc = Document::load_file(&key_path, Eol::Lf).unwrap();
        doc.insert_text("# comment\n", TypingKind::Other);
        doc.save_to(&key_path).unwrap();
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "saving 0600 file must preserve 0600 permissions");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.file_name().to_string_lossy().into_owned()))
            .collect();
        assert_eq!(left, vec!["id_ed25519".to_string()]);

        // 2. Non-regular FIFO file is rejected immediately without blocking
        let fifo = dir.join("fifo.txt");
        let cfifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
        let t0 = Instant::now();
        let err = Document::load_file(&fifo, Eol::Lf).unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(err.contains("not a regular file"), "got {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_print_pdf_never_overwrites_open_pdf_and_blocks_symlinks() {
        let dir = env::temp_dir().join(format!("nfua-np-sec-pdf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let open_pdf = dir.join("contract.pdf");
        std::fs::write(&open_pdf, b"%PDF-ORIGINAL-DO-NOT-CLOBBER").unwrap();

        // Default print path for an opened .pdf appends -print.pdf instead of matching open_pdf
        let suggested = crate::dialogs::default_print_pdf_path(Some(&open_pdf));
        assert_ne!(suggested, open_pdf);
        assert_eq!(suggested, dir.join("contract-print.pdf"));

        // Exporting directly to the currently open .pdf must fail and leave original intact
        let err = crate::dialogs::write_exported_pdf(&open_pdf, Some(&open_pdf), b"%PDF-NEW")
            .unwrap_err();
        assert!(err.contains("currently open"), "got {err}");
        assert_eq!(
            std::fs::read(&open_pdf).unwrap(),
            b"%PDF-ORIGINAL-DO-NOT-CLOBBER"
        );

        // Symlink destination is also rejected
        let link_pdf = dir.join("link.pdf");
        std::os::unix::fs::symlink(&open_pdf, &link_pdf).unwrap();
        let lerr =
            crate::dialogs::write_exported_pdf(&link_pdf, Some(&open_pdf), b"%PDF-NEW").unwrap_err();
        assert!(lerr.contains("symlink"), "got {lerr}");

        // Exporting to the separate suggested path succeeds atomically with 0600 mode
        crate::dialogs::write_exported_pdf(&suggested, Some(&open_pdf), b"%PDF-1.4\n%%EOF\n")
            .unwrap();
        assert!(suggested.exists());
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&suggested).unwrap().permissions(),
        ) & 0o777;
        assert_eq!(mode, 0o600);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_notepad_pid_and_rundir_never_uses_shared_tmp() {
        let rundir = crate::settings::rundir();
        let uid = unsafe { libc::geteuid() };
        assert_ne!(
            rundir,
            PathBuf::from(format!("/tmp/nfua-notepad-{uid}")),
            "rundir must never fall back to predictable shared /tmp path"
        );

        // Self PID is valid; spawning an unrelated binary like `sleep` is rejected by /proc/<pid>/exe check
        assert!(crate::settings::is_notepad_pid(std::process::id() as i32));
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let sleep_pid = child.id() as i32;
        assert!(
            !crate::settings::is_notepad_pid(sleep_pid),
            "sleep process must not verify as nfua-notepad"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_stale_layout_hit_test_and_pos_to_xy_never_panic_after_shrink() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let mut doc = Document::from_str("first line\nsecond long line\nthird line\nfourth line", None);
        let st = NotepadSettings::default();
        let ui = UiState::default();
        let mut surf = nfua_common_rs::shm_surface::ShmSurface::new_offscreen(800, 600);
        let mut layout = render_frame(
            &mut surf,
            &mut text,
            &mut ed_font,
            &doc,
            &st,
            &ui,
            1.0,
            true,
            (0, 120, 215),
        );

        // Shrink doc drastically without updating stale layout yet:
        // stale visual_rows now reference line 2/3 & columns past new line length.
        doc.lines = vec!["a".to_string()];
        doc.set_cursor(Pos::new(0, 1), false);

        // Neither hit_test_editor nor pos_to_xy nor ensure_caret_visible may panic on stale layout
        let _ = hit_test_editor(&mut ed_font, &doc, &st, &ui, &layout, 1.0, (200, 200));
        let _ = pos_to_xy(&mut ed_font, &doc, &st, &ui, &layout, 1.0, Pos::new(3, 12));
        let mut ui2 = ui.clone();
        ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui2, &layout, 1.0);

        // Refreshing layout resynchronizes visual_rows to the new single-line doc
        refresh_layout(
            &mut layout,
            &mut text,
            &mut ed_font,
            &doc,
            &st,
            &ui,
            800,
            600,
            1.0,
        );
        assert_eq!(layout.visual_rows.len(), 1);
        assert_eq!(layout.visual_rows[0].line, 0);
        assert_eq!(layout.visual_rows[0].col_end, 1);
    }
}
