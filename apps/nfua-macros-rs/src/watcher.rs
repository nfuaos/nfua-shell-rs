//! Low-overhead event-driven X11 watcher using `poll(2)`, XInput2, `GrabKey(GrabMode::ASYNC)`,
//! RAII grab guard, inotify, and Unix socket `LineServer`.
//!
//! 1:1 parity with `nfua_macros/watcher.py`.

use crate::engine::{HotstringMatcher, MacroExecutor, X11ExecBackend};
use crate::gate;
use crate::guard::{self, GameModeCache, GuardAtoms, WindowInfo};
use crate::model::{self, MacroRule, Rule};
use crate::store::{self, Settings};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::lockwatch;
use serde_json::json;
use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as XinputExt, XIEventMask};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as XprotoExt, EventMask, GrabMode, KeyButMask,
    ModMask, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_posix_signal(_sig: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = b'q';
        // SAFETY: `write(2)` is async-signal-safe and `fd` is a valid nonblocking pipe end.
        unsafe {
            let _ = libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

const MOD_SHIFT_BITS: u16 = 1 << 0;
const MOD_LOCK_BITS: u16 = 1 << 1;
const MOD_CTRL_BITS: u16 = 1 << 2;
const MOD_M1_BITS: u16 = 1 << 3;
const MOD_M2_BITS: u16 = 1 << 4;
const MOD_M4_BITS: u16 = 1 << 6;

const LOCK_COMBOS: &[u16] = &[
    0,
    MOD_LOCK_BITS,
    MOD_M2_BITS,
    MOD_LOCK_BITS | MOD_M2_BITS,
];

const ALL_MOD_MASK: u16 = MOD_SHIFT_BITS | MOD_CTRL_BITS | MOD_M1_BITS | MOD_M4_BITS;

/// RAII guard owning all passive `GrabKey` registrations on the X11 root window.
/// Guarantees every grabbed key is ungrabbed on Drop (even across errors or early returns).
pub struct PassiveKeyGrabGuard<'a> {
    conn: &'a RustConnection,
    root: Window,
    entries: Vec<(u8, u16, MacroRule)>,
}

impl<'a> PassiveKeyGrabGuard<'a> {
    pub fn new(conn: &'a RustConnection, root: Window) -> Self {
        Self {
            conn,
            root,
            entries: Vec::new(),
        }
    }

    pub fn ungrab_all(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        for (kc, mask, _) in self.entries.drain(..) {
            for &extra in LOCK_COMBOS {
                let _ = self
                    .conn
                    .ungrab_key(kc, self.root, ModMask::from(mask | extra));
            }
        }
        let _ = self.conn.flush();
    }

    pub fn grab(&mut self, kc: u8, mask: u16, rule: MacroRule) {
        for &extra in LOCK_COMBOS {
            let _ = self.conn.grab_key(
                false,
                self.root,
                ModMask::from(mask | extra),
                kc,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            );
        }
        self.entries.push((kc, mask, rule));
    }

    pub fn entries(&self) -> &[(u8, u16, MacroRule)] {
        &self.entries
    }
}

impl Drop for PassiveKeyGrabGuard<'_> {
    fn drop(&mut self) {
        self.ungrab_all();
    }
}

fn keysym_for_name(name: &str) -> Option<u32> {
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let cp = ch as u32;
        if (0x20..=0x7e).contains(&cp) {
            return Some(cp);
        }
        return Some(0x0100_0000 | cp);
    }
    match name {
        "BackSpace" => Some(0xff08),
        "Tab" => Some(0xff09),
        "Return" => Some(0xff0d),
        "Pause" => Some(0xff13),
        "Scroll_Lock" => Some(0xff14),
        "Escape" => Some(0xff1b),
        "Delete" => Some(0xffff),
        "Home" => Some(0xff50),
        "Left" => Some(0xff51),
        "Up" => Some(0xff52),
        "Right" => Some(0xff53),
        "Down" => Some(0xff54),
        "Prior" => Some(0xff55),
        "Next" => Some(0xff56),
        "End" => Some(0xff57),
        "Print" => Some(0xff61),
        "Insert" => Some(0xff63),
        "Menu" => Some(0xff67),
        "Num_Lock" => Some(0xff7f),
        "Caps_Lock" => Some(0xffe5),
        "space" => Some(0x0020),
        "minus" => Some(0x002d),
        "equal" => Some(0x003d),
        "plus" => Some(0x002b),
        "comma" => Some(0x002c),
        "period" => Some(0x002e),
        "slash" => Some(0x002f),
        "backslash" => Some(0x005c),
        "semicolon" => Some(0x003b),
        "apostrophe" => Some(0x0027),
        "bracketleft" => Some(0x005b),
        "bracketright" => Some(0x005d),
        "grave" => Some(0x0060),
        _ => {
            if model::is_fn_key(name) {
                let n: u32 = name[1..].parse().ok()?;
                Some(0xffbd + n)
            } else {
                None
            }
        }
    }
}

fn is_modifier_keysym(ks: u32) -> bool {
    matches!(
        ks,
        0xffe1..=0xffee | 0xfe03 | 0xfe11
    )
}

fn is_nav_keysym(ks: u32) -> bool {
    matches!(
        ks,
        0xff1b | 0xffff | 0xff50..=0xff57 | 0xff95..=0xff9c
    )
}

struct KeymapCache {
    min_kc: u8,
    per_kc: usize,
    syms: Vec<u32>,
    /// Layout-aware decoding (XKB group, AltGr, Caps) shared with every NFUA text field.
    text: nfua_common_rs::xkb::CoreKeymap,
    level3_mask: u16,
}

impl KeymapCache {
    fn load(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(reply) = cookie.reply() {
                let mut km = Self::from_parts(min_kc, reply.keysyms_per_keycode as usize, reply.keysyms);
                km.level3_mask = nfua_common_rs::xkb::level3_mask(conn, &km.text);
                return km;
            }
        }
        Self::from_parts(min_kc, 0, Vec::new())
    }

    fn from_parts(min_kc: u8, per_kc: usize, syms: Vec<u32>) -> Self {
        Self {
            min_kc,
            per_kc,
            text: nfua_common_rs::xkb::CoreKeymap::from_parts(min_kc, per_kc, syms.clone()),
            syms,
            level3_mask: nfua_common_rs::xkb::DEFAULT_LEVEL3_MASK,
        }
    }

    fn keysym_at(&self, kc: u8, col: usize) -> u32 {
        if self.per_kc == 0 || kc < self.min_kc {
            return 0;
        }
        let idx = (kc - self.min_kc) as usize * self.per_kc + col;
        self.syms.get(idx).copied().unwrap_or(0)
    }

    fn resolve_hotkey_keycode(&self, keysym_name: &str) -> Option<u8> {
        let ks = keysym_for_name(keysym_name)?;
        if self.per_kc == 0 {
            return None;
        }
        let rows = self.syms.len() / self.per_kc;
        for col in [0usize, 2, 1, 3] {
            if col >= self.per_kc {
                continue;
            }
            for row in 0..rows {
                if self.syms[row * self.per_kc + col] == ks {
                    return Some(self.min_kc.saturating_add(row as u8));
                }
            }
        }
        None
    }

    /// Typed character for `kc` under the core modifier `state` (Shift, Lock, AltGr and the
    /// XKB group bits 13-14), so triggers typed in the Ukrainian layout match too.
    fn lookup_char(&self, kc: u8, state: u16) -> Option<char> {
        let ks = self.text.lookup_with_level3(kc, state, self.level3_mask);
        if ks == 0 || is_modifier_keysym(ks) || is_nav_keysym(ks) {
            return None;
        }
        let ch = nfua_common_rs::xkb::keysym_to_char(ks)?;
        if ch.is_control() {
            return None;
        }
        Some(ch)
    }
}

pub struct WatcherConfig {
    pub display: Option<String>,
    pub socket_path: PathBuf,
    pub rules_file: PathBuf,
    pub gamemode_file: PathBuf,
}

/// Run the event-driven X11 watcher daemon in the foreground.
pub fn run_watcher(cfg: WatcherConfig) -> Result<i32, String> {
    let initial_rules = store::load_rules(Some(&cfg.rules_file), None);
    if !initial_rules.iter().any(Rule::enabled) {
        return Ok(0);
    }
    gate::require_write(None, true)?;

    let (conn, screen_num) = RustConnection::connect(cfg.display.as_deref())
        .map_err(|e| format!("cannot open X display: {e}"))?;
    let root = conn.setup().roots[screen_num].root;
    let atoms = GuardAtoms::intern(&conn)?;
    // XKB-aware connection: core states carry the active layout group (Ukrainian triggers).
    // Keymap changes then arrive as XKB events instead of core MappingNotify.
    let xkb_event = nfua_common_rs::xkb::enable_xkb_text_input(&conn);
    let mut keymap = KeymapCache::load(&conn);

    // XInput2 raw keyboard & mouse press selection on root
    conn.xinput_xi_query_version(2, 0)
        .map_err(|e| format!("XInput2 query failed: {e}"))?
        .reply()
        .map_err(|e| format!("XInput2 >= 2.0 is required: {e}"))?;

    let xi_mask = xinput::EventMask {
        deviceid: 1, // XIAllMasterDevices
        mask: vec![XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS],
    };
    conn.xinput_xi_select_events(root, &[xi_mask])
        .map_err(|e| format!("XISelectEvents failed: {e}"))?;
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .map_err(|e| format!("root PropertyChange select failed: {e}"))?;
    let _ = conn.flush();

    let Some(mut server) = LineServer::bind(&cfg.socket_path)
        .map_err(|e| format!("socket bind failed: {e}"))?
    else {
        return Err(format!(
            "daemon socket already in use: {}",
            cfg.socket_path.display()
        ));
    };

    // inotify watches on rules.json & gamemode state.json parent dirs
    let watch_paths = vec![cfg.rules_file.clone(), cfg.gamemode_file.clone()];
    let mut file_watcher = FileWatcher::new(&watch_paths).ok();

    // Signal self-pipe
    let mut pipe_fds = [-1i32; 2];
    // SAFETY: valid 2-element fd array.
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err("failed to create signal pipe".into());
    }
    let (sig_r, sig_w) = (pipe_fds[0], pipe_fds[1]);
    SIGNAL_WRITE_FD.store(sig_w, Ordering::Relaxed);

    // SAFETY: install async-signal-safe self-pipe signal handler.
    unsafe {
        libc::signal(libc::SIGTERM, handle_posix_signal as *const () as usize);
        libc::signal(libc::SIGINT, handle_posix_signal as *const () as usize);
        libc::signal(libc::SIGHUP, handle_posix_signal as *const () as usize);
    }

    let rules_file_for_cb = cfg.rules_file.clone();
    let backend = X11ExecBackend::new(
        cfg.display.clone(),
        Some(Box::new(move |rule_id: &str, next_idx: usize| {
            let _ = store::update_rotate_index(rule_id, next_idx, Some(&rules_file_for_cb), None);
        })),
    );

    let mut settings: Settings = store::load_settings(None);
    let mut rules: Vec<Rule> = initial_rules;
    let mut matcher = HotstringMatcher::new(&rules, 128);
    let mut executor = MacroExecutor::new(backend, settings.paste_restore_clipboard);
    let mut gm_cache = GameModeCache::new();
    let mut active_window = WindowInfo::default();
    let mut watched_win: Window = 0;
    let mut paused = false;
    let mut pause_reason: Option<String> = None;
    let mut grabs = PassiveKeyGrabGuard::new(&conn, root);
    let mut running = true;

    let refresh_state = |reload_config: bool,
                         settings: &mut Settings,
                         rules: &mut Vec<Rule>,
                         matcher: &mut HotstringMatcher,
                         executor: &mut MacroExecutor<X11ExecBackend>,
                         gm_cache: &mut GameModeCache,
                         active_window: &mut WindowInfo,
                         watched_win: &mut Window,
                         paused: &mut bool,
                         pause_reason: &mut Option<String>,
                         grabs: &mut PassiveKeyGrabGuard<'_>,
                         keymap: &KeymapCache,
                         rules_file: &Path,
                         gamemode_file: &Path|
     -> bool {
        if reload_config {
            *settings = store::load_settings(None);
            *rules = store::load_rules(Some(rules_file), None);
            matcher.set_rules(rules);
            executor.restore_clipboard = settings.paste_restore_clipboard;
        }
        if !rules.iter().any(Rule::enabled) {
            grabs.ungrab_all();
            return false;
        }

        let win = atoms.read_active_window(&conn, root);
        if win.xid != active_window.xid {
            matcher.reset();
        }
        *active_window = win.clone();
        if win.xid != *watched_win {
            *watched_win = win.xid;
            if win.xid != 0 && win.xid != root {
                let _ = conn.change_window_attributes(
                    win.xid,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                );
            }
        }

        let gm_on = gm_cache.is_active(gamemode_file);
        let (exe_name, child_comms) = guard::read_window_sensitive_context(&conn, win.xid);
        let reason = guard::pause_reason_with_proc(
            settings.pause_on_gamemode,
            settings.pause_on_fullscreen,
            gm_on,
            &win,
            exe_name.as_deref(),
            &child_comms,
        );
        *paused = reason.is_some();
        *pause_reason = reason;
        if *paused {
            matcher.reset();
        }

        grabs.ungrab_all();
        if !*paused {
            let mut seen = HashSet::new();
            for r in rules.iter() {
                if let Rule::Macro(m) = r {
                    if !m.enabled {
                        continue;
                    }
                    if !crate::engine::scope_matches(&m.scope, &win.wm_class, &win.title) {
                        continue;
                    }
                    let Ok((mods, keysym)) = model::parse_combo(&m.hotkey, true) else {
                        continue;
                    };
                    let Some(kc) = keymap.resolve_hotkey_keycode(&keysym) else {
                        continue;
                    };
                    let mut mask: u16 = 0;
                    for md in &mods {
                        match md.as_str() {
                            "shift" => mask |= ModMask::SHIFT.bits(),
                            "ctrl" => mask |= ModMask::CONTROL.bits(),
                            "alt" => mask |= ModMask::M1.bits(),
                            "super" => mask |= ModMask::M4.bits(),
                            _ => {}
                        }
                    }
                    if seen.insert((kc, mask)) {
                        grabs.grab(kc, mask, m.clone());
                    }
                }
            }
            let _ = conn.flush();
        }
        true
    };

    if !refresh_state(
        true,
        &mut settings,
        &mut rules,
        &mut matcher,
        &mut executor,
        &mut gm_cache,
        &mut active_window,
        &mut watched_win,
        &mut paused,
        &mut pause_reason,
        &mut grabs,
        &keymap,
        &cfg.rules_file,
        &cfg.gamemode_file,
    ) {
        cleanup_signal_pipe(sig_r, sig_w);
        return Ok(0);
    }

    // Single background lock listener so hot-path `is_session_locked_fast()` reflects live D-Bus
    // lock signals without blocking or spawning subprocesses on any keystroke.
    let _lock_listener = lockwatch::LockWatchListener::spawn(
        lockwatch::LockWatchConfig::default(),
        |_| {},
    );

    let x_fd = conn.stream().as_raw_fd();

    while running {
        // Drain any already-buffered X11 events first.
        let mut prop_needed = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    // X server gone: poll(2) would report POLLHUP forever (100% CPU spin).
                    running = false;
                    break;
                }
            };
            match ev {
                Event::MappingNotify(_) => {
                    keymap = KeymapCache::load(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    keymap = KeymapCache::load(&conn);
                }
                Event::PropertyNotify(_) => {
                    prop_needed = true;
                }
                Event::XinputRawButtonPress(_) => {
                    matcher.reset();
                }
                Event::XinputRawKeyPress(raw) => {
                    if paused {
                        continue;
                    }
                    if should_suppress_input(lockwatch::is_session_locked_fast(), paused, &mut matcher) {
                        continue;
                    }
                    if guard::is_terminal_window(&active_window.wm_class, None) {
                        let (exe, children) =
                            guard::read_window_sensitive_context(&conn, active_window.xid);
                        if guard::is_sensitive_window(
                            &active_window.wm_class,
                            &active_window.title,
                            exe.as_deref(),
                            &children,
                        )
                        .is_some()
                        {
                            matcher.reset();
                            continue;
                        }
                    }
                    if settings.pause_on_gamemode && gm_cache.is_active(&cfg.gamemode_file) {
                        prop_needed = true;
                        continue;
                    }
                    let kc = raw.detail as u8;
                    let base_ks = keymap.keysym_at(kc, 0);
                    if is_modifier_keysym(base_ks) {
                        continue;
                    }
                    let mods_bits = conn
                        .query_pointer(root)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| r.mask.bits())
                        .unwrap_or(0);
                    if (mods_bits
                        & (KeyButMask::CONTROL.bits()
                            | KeyButMask::MOD1.bits()
                            | KeyButMask::MOD4.bits()))
                        != 0
                    {
                        matcher.reset();
                        continue;
                    }
                    if base_ks == 0xff08 {
                        matcher.feed_backspace();
                        continue;
                    }
                    if is_nav_keysym(base_ks) {
                        matcher.reset();
                        continue;
                    }
                    let ch_opt = if base_ks == 0xff0d {
                        Some('\n')
                    } else if base_ks == 0xff09 {
                        Some('\t')
                    } else {
                        // The query_pointer mask carries the XKB group bits on this XKB-aware
                        // connection, so the active layout picks the character.
                        keymap.lookup_char(kc, mods_bits)
                    };
                    if let Some(ch) = ch_opt {
                        if let Some(mut hit) =
                            matcher.feed_char(ch, &active_window.wm_class, &active_window.title, true)
                        {
                            let live_win = atoms.read_active_window(&conn, root);
                            let (live_exe, live_children) =
                                guard::read_window_sensitive_context(&conn, live_win.xid);
                            if lockwatch::is_session_locked_fast()
                                || guard::is_sensitive_window(
                                    &live_win.wm_class,
                                    &live_win.title,
                                    live_exe.as_deref(),
                                    &live_children,
                                )
                                .is_some()
                            {
                                matcher.reset();
                                prop_needed = true;
                                continue;
                            }
                            let _ = executor.execute_snippet(&mut hit.rule, &hit.endchar, None);
                            // Update in-memory rotate_index for this rule too.
                            for r in &mut rules {
                                if let Rule::Snippet(s) = r {
                                    if s.id == hit.rule.id {
                                        s.rotate_index = hit.rule.rotate_index;
                                    }
                                }
                            }
                            let _ = conn.flush();
                            while let Ok(Some(ev2)) = conn.poll_for_event() {
                                if matches!(ev2, Event::PropertyNotify(_)) {
                                    prop_needed = true;
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    if paused {
                        continue;
                    }
                    if should_suppress_input(lockwatch::is_session_locked_fast(), paused, &mut matcher) {
                        continue;
                    }
                    if settings.pause_on_gamemode && gm_cache.is_active(&cfg.gamemode_file) {
                        prop_needed = true;
                        continue;
                    }
                    let clean = kp.state.bits()
                        & !(ModMask::LOCK.bits() | ModMask::M2.bits())
                        & ALL_MOD_MASK;
                    let matched_rule = grabs
                        .entries()
                        .iter()
                        .find(|(kc, mask, _)| *kc == kp.detail && *mask == clean)
                        .map(|(_, _, r)| r.clone());
                    if let Some(rule) = matched_rule {
                        matcher.reset();
                        let live_win = atoms.read_active_window(&conn, root);
                        let (live_exe, live_children) =
                            guard::read_window_sensitive_context(&conn, live_win.xid);
                        if lockwatch::is_session_locked_fast()
                            || guard::is_sensitive_window(
                                &live_win.wm_class,
                                &live_win.title,
                                live_exe.as_deref(),
                                &live_children,
                            )
                            .is_some()
                        {
                            prop_needed = true;
                            continue;
                        }
                        let _ = executor.execute_macro(&rule, None);
                        let _ = conn.flush();
                        while let Ok(Some(ev2)) = conn.poll_for_event() {
                            if matches!(ev2, Event::PropertyNotify(_)) {
                                prop_needed = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !running {
            break;
        }
        if prop_needed
            && !refresh_state(
                false,
                &mut settings,
                &mut rules,
                &mut matcher,
                &mut executor,
                &mut gm_cache,
                &mut active_window,
                &mut watched_win,
                &mut paused,
                &mut pause_reason,
                &mut grabs,
                &keymap,
                &cfg.rules_file,
                &cfg.gamemode_file,
            )
        {
            break;
        }

        // Build pollfd set
        let mut pfds = vec![
            libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_r,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: server.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let inotify_idx = if let Some(ref fw) = file_watcher {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: fw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        for cfd in server.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        // SAFETY: `pfds` points to a valid slice of `pollfd`.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            continue;
        }
        if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            && pfds[0].revents & libc::POLLIN == 0
        {
            // Lost the X connection: exit instead of spinning on POLLHUP.
            break;
        }

        // Check signal self-pipe
        if (pfds[1].revents & libc::POLLIN) != 0 {
            let mut tmp = [0u8; 64];
            // SAFETY: valid nonblocking fd & buffer.
            unsafe {
                let _ = libc::read(sig_r, tmp.as_mut_ptr().cast(), tmp.len());
            }
            break;
        }

        // Check inotify
        if let Some(idx) = inotify_idx {
            if (pfds[idx].revents & libc::POLLIN) != 0 {
                if let Some(ref mut fw) = file_watcher {
                    let _ = fw.drain_changes();
                    fw.arm_all();
                }
                if !refresh_state(
                    true,
                    &mut settings,
                    &mut rules,
                    &mut matcher,
                    &mut executor,
                    &mut gm_cache,
                    &mut active_window,
                    &mut watched_win,
                    &mut paused,
                    &mut pause_reason,
                    &mut grabs,
                    &keymap,
                    &cfg.rules_file,
                    &cfg.gamemode_file,
                ) {
                    break;
                }
            }
        }

        // Check Unix socket commands
        let mut stop_requested = false;
        let mut reload_requested = false;
        server.poll_once(|line, _peer_pid| {
            let cmd = line.trim();
            match cmd {
                "PING" => Some("PONG".to_string()),
                "STATUS" => {
                    let snips = rules
                        .iter()
                        .filter(|r| r.kind() == "snippet" && r.enabled())
                        .count();
                    let macros = rules
                        .iter()
                        .filter(|r| r.kind() == "macro" && r.enabled())
                        .count();
                    Some(
                        json!({
                            "running": true,
                            "pid": std::process::id(),
                            "paused": paused,
                            "pause_reason": pause_reason,
                            "enabled_rules": snips + macros,
                            "snippets": snips,
                            "macros": macros,
                            "active_window": active_window,
                        })
                        .to_string(),
                    )
                }
                "RELOAD" => {
                    reload_requested = true;
                    let fresh = store::load_rules(Some(&cfg.rules_file), None);
                    if !fresh.iter().any(Rule::enabled) {
                        stop_requested = true;
                        Some("OK idle-exit".to_string())
                    } else {
                        Some("OK reloaded".to_string())
                    }
                }
                "STOP" | "QUIT" => {
                    stop_requested = true;
                    Some("OK stopping".to_string())
                }
                _ => None,
            }
        });

        if reload_requested
            && !refresh_state(
                true,
                &mut settings,
                &mut rules,
                &mut matcher,
                &mut executor,
                &mut gm_cache,
                &mut active_window,
                &mut watched_win,
                &mut paused,
                &mut pause_reason,
                &mut grabs,
                &keymap,
                &cfg.rules_file,
                &cfg.gamemode_file,
            )
        {
            running = false;
        }
        if stop_requested {
            running = false;
        }
    }

    drop(grabs);
    drop(server);
    cleanup_signal_pipe(sig_r, sig_w);
    Ok(0)
}

fn should_suppress_input(is_locked: bool, paused: bool, matcher: &mut HotstringMatcher) -> bool {
    if paused || is_locked {
        matcher.reset();
        true
    } else {
        false
    }
}

fn cleanup_signal_pipe(sig_r: i32, sig_w: i32) {
    SIGNAL_WRITE_FD.store(-1, Ordering::Relaxed);
    // SAFETY: restoring default signal handlers and closing owned pipe fds.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::signal(libc::SIGHUP, libc::SIG_DFL);
        libc::close(sig_r);
        libc::close(sig_w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // keycode 10: a A ф Ф ; keycode 11: Tab ; keycode 12: Shift_L.
    fn us_ua() -> KeymapCache {
        KeymapCache::from_parts(
            10,
            4,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, //
                0xff09, 0, 0, 0, //
                0xffe1, 0, 0, 0,
            ],
        )
    }

    #[test]
    fn triggers_typed_in_the_ukrainian_layout_decode_as_cyrillic() {
        // Regression: the daemon read group 0 only, so `;підп` triggers never matched.
        let km = us_ua();
        let g1: u16 = 1 << 13;
        assert_eq!(km.lookup_char(10, 0), Some('a'));
        assert_eq!(km.lookup_char(10, 1), Some('A'));
        assert_eq!(km.lookup_char(10, g1), Some('ф'));
        assert_eq!(km.lookup_char(10, g1 | 1), Some('Ф'));
        assert_eq!(km.lookup_char(10, g1 | 2), Some('Ф'), "Caps Lock");
        // Modifiers, function keys and unknown keycodes never become text.
        assert_eq!(km.lookup_char(11, 0), None);
        assert_eq!(km.lookup_char(12, 0), None);
        assert_eq!(km.lookup_char(3, 0), None);
        assert_eq!(km.lookup_char(250, g1), None);
    }

    #[test]
    fn empty_keymap_never_panics() {
        let km = KeymapCache::from_parts(8, 0, Vec::new());
        assert_eq!(km.lookup_char(10, 0), None);
        assert_eq!(km.keysym_at(10, 0), 0);
        assert_eq!(km.resolve_hotkey_keycode("a"), None);
        let km = us_ua();
        assert_eq!(km.resolve_hotkey_keycode("a"), Some(10));
        assert_eq!(km.resolve_hotkey_keycode("F13"), None);
    }

    #[test]
    fn locked_session_suppresses_and_resets_hotstring_matcher() {
        let s = crate::model::normalize_rule_value(&serde_json::json!({
            "id": "s_lock",
            "kind": "snippet",
            "name": "Sig",
            "trigger": ";sig",
            "boundary": "endchar",
            "template": "SecretSignature",
        }))
        .unwrap();
        let mut m = HotstringMatcher::new(&[s], 64);
        assert!(!should_suppress_input(false, false, &mut m));
        for ch in ";sig".chars() {
            let _ = m.feed_char(ch, "", "", true);
        }
        assert_eq!(m.buffer_text(), ";sig");

        // When locked, raw input is suppressed and the buffered partial trigger is wiped.
        assert!(should_suppress_input(true, false, &mut m));
        assert!(m.buffer_text().is_empty());
    }
}
