//! 1:1 Pixel-Perfect & Behavior-Perfect Esports NFUA Games Hub X11 GUI.
//!
//! Uses `nfua_common_rs::{window_geom, xcursor, wheel, clipboard, dialogs, context_menu,
//! shm_surface, text, icon_loader, ipc, cli, theme}` with MIT-SHM atomic zero-flicker
//! presentation, async cover decoding, live IPC socket, and full keyboard/mouse interaction.

use std::collections::{HashMap, HashSet};
use std::env;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::covers::{CoverLoader, CoverMode};
use crate::library::{self, Game, LaunchPlan, LibraryScan, LinksSnapshot};
use crate::pe;
use crate::setup;
use crate::store::{
    self, GameProfile, PickCandidate, PickEntry, Settings, APP, CPU_MODES, DISPLAY_NAME, FPS_MAX,
    HUD_MODES, SHORT, SORTS, TILE_VIEWS, VERSION, VIEWS,
};
use crate::webapi;
use crate::theme_esports::{
    blit_chamfer_image, blit_image_clipped, blend_chamfer_rect, blend_chamfer_shade_v,
    draw_caret_tri, draw_checkbox, draw_chip, draw_esports_card, draw_gold_corner_tick,
    draw_spaced_text, draw_tile_glow, draw_ui_icon, fill_carbon_weave, fill_chamfer_grad_v,
    fill_chamfer_rect, initials, measure_spaced_text, stroke_chamfer_rect, wrap_lines,
    ChamferCorners, ClipRect, EsportsPalette, UiIcon,
};

const DEFAULT_W: i32 = 1480;
const DEFAULT_H: i32 = 920;
const MIN_W: i32 = 900;
const MIN_H: i32 = 560;
const NAV_W: i32 = 236;
const PANEL_W: i32 = 500;
const SCROLLBAR_W: i32 = 14;

const XK_BACKSPACE: u32 = 0xff08;

const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_MENU: u32 = 0xff67;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;

static STOP: AtomicBool = AtomicBool::new(false);

/// Sorts one `poll_for_event()` result: `(event, lost)`. An `Err` means the X server is
/// gone (logout, crash): its socket stays readable forever, so a loop that treated the
/// error as "no events" would spin at 100% CPU in state R instead of exiting.
fn sort_x_poll<E>(r: Result<Option<Event>, E>) -> (Option<Event>, bool) {
    match r {
        Ok(ev) => (ev, false),
        Err(_) => (None, true),
    }
}

/// Next queued X event; on a dead X connection raises `STOP`, which every window and
/// dialog loop checks, so the app exits cleanly instead of spinning.
fn next_x_event(conn: &RustConnection) -> Option<Event> {
    let (ev, lost) = sort_x_poll(conn.poll_for_event());
    if lost && !STOP.swap(true, Ordering::SeqCst) {
        eprintln!("nfua-games: X connection lost, exiting");
    }
    ev
}

/// Write end of the signal self-pipe (`-1` until `run_window` creates it).
static SIG_WAKE_WR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    // Async-signal-safe wakeup: the signal may land on a worker thread, so the main
    // thread's blocking `poll(2)` is woken through the pipe, not by EINTR.
    let fd = SIG_WAKE_WR.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// Read end of the signal self-pipe (`-1` until `run_window` creates it).
static SIG_WAKE_RD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Modal dialog wait: returns a queued event at once, otherwise blocks in `poll(2)` on the
/// X11 fd (+ the signal pipe) with no timeout, so an idle dialog causes zero wakeups.
fn wait_x_or_signal(conn: &RustConnection, xfd: i32) -> Option<Event> {
    if let Some(ev) = next_x_event(conn) {
        return Some(ev);
    }
    let mut pfds = [
        libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: SIG_WAKE_RD.load(Ordering::SeqCst), events: libc::POLLIN, revents: 0 },
    ];
    // A negative fd is ignored by poll(2) (no signal pipe in --shot / tests).
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1);
    }
    None
}

/// Non-blocking, close-on-exec self-pipe `(read, write)` for signal wakeups.
fn sig_wake_pipe() -> Option<(i32, i32)> {
    let mut fds = [-1i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    (rc == 0).then_some((fds[0], fds[1]))
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub initial_game: Option<String>,
    pub standalone: bool,
    pub shot: Option<PathBuf>,
    pub show_picks: bool,
    pub pending_demo: bool,
    pub force_layout: Option<String>,
    pub force_theme: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    Grid,
    Search,
    Env,
}

#[derive(Debug, Clone)]
enum HitAction {
    SearchBox,
    SearchClear,
    ShowSeg(String),
    SortCombo(i32, i32),
    TilesCombo(i32, i32),
    WhatToPlay,
    AddGame(i32, i32),
    OpenSettings,
    Refresh,
    NavItem(String),
    SteamSetupBtn,
    SteamUndoBtn,
    ConnectSteamBtn,
    SetupCardYes,
    SetupCardNo,
    PickCover(String),
    PickPlay(String),
    PickSnooze(String),
    PickToggleNotInstalled,
    PickShuffle,
    PickClose,
    GridTile(String),
    ListHeader(String),
    ListRow(String),
    GridScrollbar(VScrollbar),
    PanelScrollbar(VScrollbar),
    PlayBtn,
    FavToggle,
    PendingApplyBtn,
    GmSeg(String),
    CpuCombo(i32, i32),
    FpsUp,
    FpsDown,
    FpsField,
    HudCombo(i32, i32),
    PresetCombo(i32, i32),
    RestoreToggle,
    SteamOptToggle,
    AdvToggle,
    CopyWrapBtn,
    EnvField,
    ToolBtn(String),
    Wow64Toggle,
    ChooseCoverBtn,
    HideToggle,
    UninstallBtn,
}

#[derive(Debug, Clone)]
struct HitRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cursor: CursorKind,
    action: HitAction,
}

impl HitRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

struct ToastState {
    text: String,
    warn: bool,
    until: Instant,
}

struct AppState {
    settings: Settings,
    scan: LibraryScan,
    profiles: HashMap<String, GameProfile>,
    steam_records: HashMap<String, store::SteamOptionRecord>,
    pending_steam: HashSet<String>,
    links: LinksSnapshot,
    view: String,
    show_value: String,
    search_text: String,
    selected_id: Option<String>,
    hover_tile: Option<String>,
    hover_nav: Option<String>,
    hover_play: bool,
    focus: FocusField,
    advanced_open: bool,
    env_edit_text: String,
    env_edit_gid: Option<String>,
    picks_open: bool,
    picks: Vec<PickEntry>,
    picks_sub: String,
    grid_scroll: i32,
    grid_max_scroll: i32,
    panel_scroll: i32,
    panel_max_scroll: i32,
    list_sort_col: String,
    list_sort_desc: bool,
    toast: Option<ToastState>,
    last_click_gid: Option<String>,
    last_click_time: Instant,
    sync_covers: bool,
    pending_demo: bool,
    force_theme: Option<String>,
    // Scrollbar dragging
    drag_grid_sb: Option<(VScrollbar, i32)>,
    drag_panel_sb: Option<(VScrollbar, i32)>,
    // Regions for wheel routing
    mid_rect: (i32, i32, i32, i32),
    panel_rect: (i32, i32, i32, i32),
    fps_rect: (i32, i32, i32, i32),
    visible_cache: Vec<usize>,
    visible_cols: i32,
}

impl AppState {
    fn new(opts: &RunOptions) -> Self {
        let mut settings = Settings::load();
        if let Some(ref lay) = opts.force_layout {
            settings.layout = lay.clone();
        }
        let mut scan = library::scan(true);
        if opts.pending_demo {
            scan.steam.running = true;
            settings.steam_options_all = true;
            settings.steam_setup_asked = true;
        }
        let profiles = store::load_all_profiles();
        let steam_records = store::load_steam_records();
        let pending_steam = library::pending_steam_appids(&scan.games, &settings, &profiles);
        let view = settings.start_view.clone();
        let show_value = settings.show.clone();
        let list_sort_col = settings.list_sort.clone();
        let list_sort_desc = settings.list_sort_desc;

        let mut st = Self {
            settings,
            scan,
            profiles,
            steam_records,
            pending_steam,
            links: LinksSnapshot::default(),
            view,
            show_value,
            search_text: String::new(),
            selected_id: opts.initial_game.clone(),
            hover_tile: None,
            hover_nav: None,
            hover_play: false,
            focus: FocusField::Grid,
            advanced_open: false,
            env_edit_text: String::new(),
            env_edit_gid: None,
            picks_open: false,
            picks: Vec::new(),
            picks_sub: String::new(),
            grid_scroll: 0,
            grid_max_scroll: 0,
            panel_scroll: 0,
            panel_max_scroll: 0,
            list_sort_col,
            list_sort_desc,
            toast: None,
            last_click_gid: None,
            last_click_time: Instant::now() - Duration::from_secs(10),
            sync_covers: opts.shot.is_some(),
            pending_demo: opts.pending_demo,
            force_theme: opts.force_theme.clone(),
            drag_grid_sb: None,
            drag_panel_sb: None,
            mid_rect: (0, 0, 0, 0),
            panel_rect: (0, 0, 0, 0),
            fps_rect: (0, 0, 0, 0),
            visible_cache: Vec::new(),
            visible_cols: 3,
        };
        st.rebuild_visible();
        // First-fill empty filter fallback (matches Python window.py lines 512-519)
        if st.visible_cache.is_empty() && !st.scan.games.is_empty() && (st.show_value != "all" || st.view != "all") {
            st.show_value = "all".into();
            st.view = "all".into();
            st.rebuild_visible();
        }
        if let Some(ref want) = opts.initial_game {
            if let Some(g) = st.scan.find(want).cloned() {
                st.select_game(&g.id);
            }
        }
        if st.selected_id.is_none() {
            if let Some(&first_idx) = st.visible_cache.first() {
                st.selected_id = Some(st.scan.games[first_idx].id.clone());
            }
        }
        st.sync_env_field();
        if opts.show_picks {
            st.run_what_to_play(false, &[]);
        }
        st
    }

    fn effective_dark(&self) -> bool {
        if let Some(ref ft) = self.force_theme {
            return ft != "light";
        }
        match self.settings.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => theme::current_theme().apps_mode != ThemeMode::Light,
        }
    }

    fn palette(&self) -> EsportsPalette {
        let th = theme::current_theme();
        let dark = self.effective_dark();
        let bg = if dark { (0x0a, 0x0e, 0x15) } else { (0xe9, 0xed, 0xf3) };
        let raw_accent = theme::hex_to_rgb(&th.accent).unwrap_or((0x00, 0x78, 0xd7));
        let accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
        EsportsPalette::for_mode(dark, accent)
    }

    fn say_toast(&mut self, text: impl Into<String>, ms: u64, warn: bool) {
        self.toast = Some(ToastState {
            text: text.into(),
            warn,
            until: Instant::now() + Duration::from_millis(ms),
        });
    }

    fn selected_game(&self) -> Option<&Game> {
        let id = self.selected_id.as_deref()?;
        self.scan.games.iter().find(|g| g.id == id)
    }

    fn profile_of(&self, gid: &str) -> GameProfile {
        self.profiles.get(gid).cloned().unwrap_or_default()
    }

    fn sync_env_field(&mut self) {
        let gid = self.selected_id.clone();
        if gid != self.env_edit_gid {
            self.env_edit_text = gid
                .as_deref()
                .map(|id| self.profile_of(id).env)
                .unwrap_or_default();
            self.env_edit_gid = gid;
        }
    }

    fn reload_library(&mut self) {
        let mut sc = library::scan(true);
        if self.pending_demo {
            sc.steam.running = true;
        }
        self.scan = sc;
        self.profiles = store::load_all_profiles();
        self.steam_records = store::load_steam_records();
        self.pending_steam =
            library::pending_steam_appids(&self.scan.games, &self.settings, &self.profiles);
        self.rebuild_visible();
        self.sync_env_field();
    }

    fn rebuild_visible(&mut self) {
        let mut indices: Vec<usize> = self
            .scan
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| library::matches_filter(g, &self.view, &self.search_text, &self.show_value))
            .map(|(i, _)| i)
            .collect();

        if self.settings.layout == "list" && self.list_sort_col != "none" {
            let col = self.list_sort_col.as_str();
            let desc = self.list_sort_desc;
            indices.sort_by(|&a, &b| {
                let ga = &self.scan.games[a];
                let gb = &self.scan.games[b];
                let ord = match col {
                    "name" => ga.sort_name.cmp(&gb.sort_name),
                    "source" => ga.source_list_label().cmp(gb.source_list_label()),
                    "state" => ga.state_list_label().cmp(gb.state_list_label()),
                    "size" => ga.size.cmp(&gb.size),
                    "last" => ga.last_played.cmp(&gb.last_played),
                    "time" => ga.playtime.cmp(&gb.playtime),
                    _ => ga.sort_name.cmp(&gb.sort_name),
                };
                if desc { ord.reverse() } else { ord }
            });
        } else {
            let sort = if self.view == "recent" {
                "recent"
            } else {
                self.settings.sort.as_str()
            };
            indices.sort_by(|&a, &b| {
                let ga = &self.scan.games[a];
                let gb = &self.scan.games[b];
                let inst_ord = gb.is_installed().cmp(&ga.is_installed());
                if inst_ord != std::cmp::Ordering::Equal {
                    return inst_ord;
                }
                match sort {
                    "name" => ga.sort_name.cmp(&gb.sort_name),
                    "playtime" => gb.playtime.cmp(&ga.playtime).then_with(|| ga.sort_name.cmp(&gb.sort_name)),
                    _ => gb.last_played.cmp(&ga.last_played).then_with(|| ga.sort_name.cmp(&gb.sort_name)),
                }
            });
        }

        self.visible_cache = indices;
        let cur_ok = self
            .selected_id
            .as_deref()
            .is_some_and(|id| self.visible_cache.iter().any(|&i| self.scan.games[i].id == id));
        if !cur_ok {
            self.selected_id = self.visible_cache.first().map(|&i| self.scan.games[i].id.clone());
            self.panel_scroll = 0;
        }
        self.sync_env_field();
    }

    fn select_game(&mut self, gid: &str) {
        if let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() {
            if !library::matches_filter(&g, &self.view, &self.search_text, &self.show_value) {
                if !library::matches_filter(
                    &g,
                    if g.hidden { "hidden" } else { "all" },
                    "",
                    &self.show_value,
                ) {
                    self.show_value = "all".into();
                }
                self.search_text.clear();
                self.view = if g.hidden { "hidden" } else { "all" }.into();
                self.rebuild_visible();
            }
            if self.selected_id.as_deref() != Some(gid) {
                self.selected_id = Some(gid.to_string());
                self.panel_scroll = 0;
                self.sync_env_field();
            }
        }
    }

    fn run_what_to_play(&mut self, again: bool, keep: &[String]) {
        let pick_all = self.settings.pick_not_installed;
        let show = if pick_all && self.show_value == "installed" {
            "all"
        } else {
            self.show_value.as_str()
        };
        let pool_games: Vec<&Game> = self
            .scan
            .games
            .iter()
            .filter(|g| library::matches_filter(g, &self.view, &self.search_text, show))
            .collect();
        let cands: Vec<PickCandidate<'_>> = pool_games
            .iter()
            .map(|g| PickCandidate {
                id: &g.id,
                name: &g.name,
                playtime: g.playtime,
                last_played: g.last_played,
                installed: g.is_installed(),
                available: g.available,
                hidden: g.hidden,
                running: g.running,
            })
            .collect();
        let exclude: Vec<String> = if again || !keep.is_empty() {
            self.picks.iter().map(|p| p.id.clone()).collect()
        } else {
            Vec::new()
        };
        let cap = 3usize;
        let got = if !keep.is_empty() {
            let mut kept: Vec<PickEntry> = self
                .picks
                .iter()
                .filter(|p| keep.iter().any(|k| k == &p.id))
                .cloned()
                .collect();
            let fresh = store::pick_games(&cands, cap, pick_all, &exclude, None, None);
            for f in fresh {
                if kept.len() >= cap {
                    break;
                }
                if !kept.iter().any(|k| k.id == f.id) {
                    kept.push(f);
                }
            }
            kept
        } else {
            store::pick_games(&cands, cap, pick_all, &exclude, None, None)
        };
        let n_pool = pool_games
            .iter()
            .filter(|g| pick_all || g.is_installed())
            .count();
        let expanded = pick_all && self.show_value == "installed" && n_pool > self.visible_cache.len();
        self.picks_sub = if expanded {
            format!("from {n_pool} game{}", if n_pool == 1 { "" } else { "s" })
        } else {
            format!("from {n_pool} game{} shown", if n_pool == 1 { "" } else { "s" })
        };
        self.picks = got;
        self.picks_open = true;
    }

    fn update_profile<F>(&mut self, gid: &str, f: F)
    where
        F: FnOnce(&mut GameProfile),
    {
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        let mut prof = self.profile_of(gid);
        f(&mut prof);
        if let Err(e) = store::save_profile(gid, &prof) {
            self.say_toast(e, 5000, true);
            return;
        }
        self.profiles.insert(gid.to_string(), prof.clone());
        if let Some(g) = self.scan.games.iter_mut().find(|g| g.id == gid) {
            g.favourite = prof.favourite;
            g.hidden = prof.hidden;
        }
        self.pending_steam =
            library::pending_steam_appids(&self.scan.games, &self.settings, &self.profiles);
        self.rebuild_visible();
    }

    fn trigger_play(&mut self, gid: &str, conn: &RustConnection, screen_num: usize, win: u32, text: &mut TextEngine, scale: f32, repaint: &mut dyn FnMut()) {
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        if g.running {
            self.say_toast(format!("{} is running.", g.name), 4000, false);
            return;
        }
        if g.installing {
            self.say_toast(format!("{} is being installed by Steam.", g.name), 4000, false);
            return;
        }
        if !g.installed && g.source == "steam" {
            self.trigger_steam_action(gid, "install");
            return;
        }
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        if self.settings.confirm_play {
            let light = !self.effective_dark();
            let title = format!("Start {}", g.name);
            let heading = format!("Start {}?", g.name);
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: &title,
                    heading: &heading,
                    body: "You asked to be asked before a game starts (Settings: Ask before starting a game).",
                    confirm_label: "Play",
                    cancel_label: "Cancel",
                    danger: false,
                },
                repaint,
            );
            if !ok {
                self.say_toast(format!("{} was not started.", g.name), 3000, false);
                return;
            }
        }
        // R23: 1-Click Apply & Play when a Steam game has pending launch options!
        let is_pending = g.source == "steam" && !g.appid.is_empty() && self.pending_steam.contains(&g.appid);
        if is_pending {
            let res = library::apply_steam_options_to_disk(&self.scan, &self.settings, &self.profiles, true);
            match res {
                Ok(n) => {
                    self.pending_steam.remove(&g.appid);
                    self.reload_library();
                    self.say_toast(
                        format!("Steam settings applied ({n} updated). Starting {} ...", g.name),
                        5000,
                        false,
                    );
                }
                Err(e) => {
                    self.say_toast(e, 6000, true);
                    return;
                }
            }
        } else {
            self.say_toast(format!("Starting {} ...", g.name), 4000, false);
        }

        // Never launch real games in test/dry-run mode
        if env::var("NFUA_GAMES_DRYRUN").is_ok_and(|v| !v.is_empty())
            || env::var("NFUA_GAMES_FENCE").is_ok_and(|v| !v.is_empty())
        {
            return;
        }
        if let Some(prog) = g.launch.first() {
            let mut cmd = Command::new(prog);
            cmd.args(&g.launch[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // Reaped by a waiter thread: an exited game never lingers as a zombie.
            if let Err(e) = nfua_common_rs::paths::spawn_reaped(&mut cmd) {
                self.say_toast(format!("Could not start {}: {e}", g.name), 6000, true);
            }
        }
    }

    fn trigger_steam_action(&mut self, gid: &str, which: &str) {
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        if g.source == "steam" && !g.appid.is_empty() {
            self.say_toast(
                format!(
                    "Steam's {} window opens for {}.",
                    if which == "install" { "install" } else { "uninstall" },
                    g.name
                ),
                4000,
                false,
            );
            if env::var("NFUA_GAMES_DRYRUN").is_err() && env::var("NFUA_GAMES_FENCE").is_err() {
                let uri = format!("steam://{which}/{}", g.appid);
                let mut cmd = Command::new("steam");
                cmd.arg(uri)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
            }
        } else {
            self.say_toast(format!("Uninstall for {} requires confirmation.", g.name), 4000, false);
        }
    }

    fn trigger_tool(&mut self, gid: &str, tool: &str) {
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        let target = match tool {
            "folder" => g.folder.clone(),
            "prefix" => g.prefix.clone(),
            "logs" => store::state_dir().join("logs").to_string_lossy().into_owned(),
            _ => g.prefix.clone(),
        };
        if target.is_empty() {
            self.say_toast(format!("No {tool} available for {}.", g.name), 3500, true);
            return;
        }
        self.say_toast(format!("Opening {tool}: {target}"), 3500, false);
        if env::var("NFUA_GAMES_DRYRUN").is_err() && env::var("NFUA_GAMES_FENCE").is_err() {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
        }
    }

    fn apply_all_steam_setup(&mut self) {
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        let _ = self.settings.save_key("steam_options_all", json!(true));
        let _ = self.settings.save_key("steam_setup_asked", json!(true));
        match library::apply_steam_options_to_disk(&self.scan, &self.settings, &self.profiles, true) {
            Ok(n) => {
                self.reload_library();
                if n > 0 {
                    self.say_toast(
                        format!("{n} Steam game{} set up.", if n == 1 { "" } else { "s" }),
                        4000,
                        false,
                    );
                } else {
                    self.say_toast("Your Steam games are set up.", 4000, false);
                }
            }
            Err(e) => self.say_toast(e, 6000, true),
        }
    }

    fn undo_all_steam_setup(&mut self) {
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        let _ = self.settings.save_key("steam_options_all", json!(false));
        for g in &self.scan.games {
            if g.source == "steam" {
                let mut p = self.profile_of(&g.id);
                if p.steam_option != "default" {
                    p.steam_option = "default".into();
                    let _ = store::save_profile(&g.id, &p);
                }
            }
        }
        self.profiles = store::load_all_profiles();
        match library::apply_steam_options_to_disk(&self.scan, &self.settings, &self.profiles, true) {
            Ok(_) => {
                self.reload_library();
                self.say_toast("Steam launch options restored.", 4000, false);
            }
            Err(e) => self.say_toast(e, 6000, true),
        }
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("view".into(), json!(self.view));
        m.insert("games".into(), json!(self.scan.games.len()));
        m.insert("shown".into(), json!(self.visible_cache.len()));
        m.insert("selected".into(), json!(self.selected_id));
        m.insert("search".into(), json!(self.search_text));
        m.insert("layout".into(), json!(self.settings.layout));
        m.insert("show".into(), json!(self.show_value));
        m.insert("picks_open".into(), json!(self.picks_open));
        m.insert("pending_steam".into(), json!(self.pending_steam.len()));
        m.insert("online_covers".into(), json!(self.settings.online_covers));
        m.insert(
            "steam_shader_precaching".into(),
            json!(self.settings.steam_shader_precaching),
        );
        m
    }
}

// ---------------------------------------------------------------------------
// Rendering Engine (100% 1:1 with Python `window.py` + `grid.py` + `gamelist.py` + `panel.py` + `picks_card.py`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_all(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    scale: f32,
) -> Vec<HitRect> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = st.palette();
    let full_clip = ClipRect::full(surf);
    let mut hits = Vec::with_capacity(128);

    surf.clear(pal.window);

    // 1. TopBar (carbon weave + 2px gold bottom border)
    let top_h = render_topbar(surf, text, st, &pal, scale, w, &mut hits);

    // 2. Body columns: Left Nav (236) | Center Library (flex) | Right Panel (500)
    let nav_w = s(NAV_W);
    let panel_w = s(PANEL_W).min((w - nav_w - s(240)).max(s(360)));
    let mid_x = nav_w;
    let mid_w = (w - nav_w - panel_w).max(s(200));
    let panel_x = mid_x + mid_w;
    let body_y = top_h;
    let body_h = (h - top_h).max(1);

    st.mid_rect = (mid_x, body_y, mid_w, body_h);
    st.panel_rect = (panel_x, body_y, panel_w, body_h);

    render_sidebar(surf, text, st, &pal, scale, 0, body_y, nav_w, body_h, &mut hits);
    render_center(
        surf,
        text,
        covers,
        st,
        &pal,
        scale,
        mid_x,
        body_y,
        mid_w,
        body_h,
        &mut hits,
    );
    render_panel(
        surf,
        text,
        covers,
        st,
        &pal,
        scale,
        panel_x,
        body_y,
        panel_w,
        body_h,
        &mut hits,
    );

    // 3. Toast overlay (bottom center)
    if let Some(ref toast) = st.toast {
        if Instant::now() < toast.until {
            let max_tw = (w - s(40)).min(s(560)).max(s(220));
            let lines = wrap_lines(text, &toast.text, max_tw - s(28), 12.0, scale, FontRole::UiRegular, 3);
            let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let th = s(16) + (lines.len() as i32) * (lh + s(2));
            let tx = (w - max_tw) / 2;
            let ty = h - th - s(20);
            surf.fill_rect(tx, ty, max_tw, th, pal.card);
            surf.stroke_rect(
                tx,
                ty,
                max_tw,
                th,
                s(1).max(1),
                if toast.warn { pal.danger } else { pal.accent },
            );
            for (i, ln) in lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    tx + s(14),
                    ty + s(8) + (i as i32) * (lh + s(2)) + asc,
                    tx + max_tw - s(14),
                    ln,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
    }

    let _ = full_clip;
    hits
}

#[allow(clippy::too_many_arguments)]
fn render_topbar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    pal: &EsportsPalette,
    scale: f32,
    w: i32,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_l = s(20);
    let pad_r = s(16);
    let pad_t = s(12);
    let pad_b = s(14);
    let sp = s(10);
    let ctrl_h = s(30);

    // Measure every fixed control
    let title_str = DISPLAY_NAME.to_uppercase();
    let title_sp = s(3).max(1);
    let title_w = measure_spaced_text(text, &title_str, 17.0, scale, FontRole::UiBold, title_sp);

    let n_inst = st
        .scan
        .games
        .iter()
        .filter(|g| library::matches_filter(g, "all", "", "installed"))
        .count();
    let n_not = st
        .scan
        .games
        .iter()
        .filter(|g| library::matches_filter(g, "all", "", "not_installed"))
        .count();
    let n_all = st
        .scan
        .games
        .iter()
        .filter(|g| library::matches_filter(g, "all", "", "all"))
        .count();
    let seg_items = [
        ("installed", format!("Installed ({n_inst})")),
        ("not_installed", format!("Not installed ({n_not})")),
        ("all", format!("All ({n_all})")),
    ];
    let seg_ws: Vec<i32> = seg_items
        .iter()
        .map(|(_, t)| text.measure_width(t, 12.0, scale, FontRole::UiBold) + s(24))
        .collect();
    let seg_w: i32 = seg_ws.iter().sum();

    let sort_lbl = SORTS
        .iter()
        .find(|(k, _)| *k == st.settings.sort)
        .map(|(_, t)| *t)
        .unwrap_or("Last played");
    let sort_w = text.measure_width(sort_lbl, 12.0, scale, FontRole::UiRegular) + s(34);

    let view_key = if st.settings.layout == "list" {
        "list"
    } else {
        st.settings.tile_size.as_str()
    };
    let tiles_lbl = TILE_VIEWS
        .iter()
        .find(|(k, _)| *k == view_key)
        .map(|(_, t)| *t)
        .unwrap_or("Large tiles");
    let tiles_w = text.measure_width(tiles_lbl, 12.0, scale, FontRole::UiRegular) + s(34);

    let pick_w = text.measure_width("What to play?", 12.0, scale, FontRole::UiRegular) + s(28);
    let add_w = text.measure_width("Add a game...", 12.0, scale, FontRole::UiRegular) + s(34);
    let set_w = text.measure_width("Settings...", 12.0, scale, FontRole::UiRegular) + s(28);
    let ref_w = ctrl_h;

    let fixed_1row = pad_l
        + pad_r
        + title_w
        + s(8)
        + seg_w
        + sort_w
        + tiles_w
        + pick_w
        + add_w
        + set_w
        + ref_w
        + sp * 8;
    let two_rows = (w - fixed_1row) < s(160);
    let top_h = if two_rows {
        pad_t + ctrl_h + s(8) + ctrl_h + pad_b
    } else {
        pad_t + ctrl_h + pad_b
    };

    let clip = ClipRect::rect(0, 0, w, top_h);
    fill_carbon_weave(surf, 0, 0, w, top_h, scale, pal, clip);
    let gold_w = s(2).max(1);
    surf.fill_rect(0, top_h - gold_w, w, gold_w, pal.gold_line);

    // Row 1
    let r1_y = pad_t;
    let mut x = pad_l;
    let (t_asc, _, t_lh) = text.line_metrics(17.0, scale, FontRole::UiBold);
    draw_spaced_text(
        surf,
        text,
        x,
        r1_y + (ctrl_h - t_lh) / 2 + t_asc,
        x + title_w + s(8),
        &title_str,
        17.0,
        scale,
        FontRole::UiBold,
        title_sp,
        pal.text,
    );
    x += title_w + s(18);

    let search_avail = if two_rows {
        w - pad_r - seg_w - sp - x
    } else {
        (w - fixed_1row).clamp(s(160), s(320))
    };
    let search_w = search_avail.clamp(s(140), s(320));
    draw_text_input(
        surf,
        text,
        x,
        r1_y,
        search_w,
        ctrl_h,
        &st.search_text,
        "Search games",
        st.focus == FocusField::Search,
        true,
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x,
        y: r1_y,
        w: search_w - if st.search_text.is_empty() { 0 } else { s(26) },
        h: ctrl_h,
        cursor: CursorKind::Text,
        action: HitAction::SearchBox,
    });
    if !st.search_text.is_empty() {
        let cx = x + search_w - s(24);
        surf.draw_x_mark(cx, r1_y + s(6), s(18), s(18), s(4), s(1).max(1), pal.text_dim);
        hits.push(HitRect {
            x: cx,
            y: r1_y,
            w: s(24),
            h: ctrl_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SearchClear,
        });
    }

    // Right-aligned controls on Row 1 (or split to Row 2)
    let seg_x = if two_rows {
        w - pad_r - seg_w
    } else {
        w - pad_r - (seg_w + sort_w + tiles_w + pick_w + add_w + set_w + ref_w + sp * 6)
    };
    let seg_pairs: Vec<(&str, &str)> = seg_items.iter().map(|(k, v)| (*k, v.as_str())).collect();
    draw_segmented(
        surf,
        text,
        seg_x,
        r1_y,
        &seg_ws,
        ctrl_h,
        &seg_pairs,
        &st.show_value,
        true,
        pal,
        scale,
        clip,
        |val, rx, ry, rw, rh| {
            hits.push(HitRect {
                x: rx,
                y: ry,
                w: rw,
                h: rh,
                cursor: CursorKind::Pointer,
                action: HitAction::ShowSeg(val.to_string()),
            });
        },
    );

    let (mut cx, cy) = if two_rows {
        (pad_l, r1_y + ctrl_h + s(8))
    } else {
        (seg_x + seg_w + sp, r1_y)
    };

    // Sort combo
    draw_combo_box(surf, text, cx, cy, sort_w, ctrl_h, sort_lbl, true, pal, scale, clip);
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: sort_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::SortCombo(cx, cy + ctrl_h),
    });
    cx += sort_w + sp;

    // Tiles/List combo
    draw_combo_box(surf, text, cx, cy, tiles_w, ctrl_h, tiles_lbl, true, pal, scale, clip);
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: tiles_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::TilesCombo(cx, cy + ctrl_h),
    });
    cx += tiles_w + sp;

    if two_rows {
        let right_group = pick_w + add_w + set_w + ref_w + sp * 3;
        cx = (w - pad_r - right_group).max(cx);
    }

    // What to play?
    draw_push_button(
        surf,
        text,
        cx,
        cy,
        pick_w,
        ctrl_h,
        "What to play?",
        false,
        st.picks_open,
        true,
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: pick_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::WhatToPlay,
    });
    cx += pick_w + sp;

    // Add a game...
    draw_push_button(
        surf,
        text,
        cx,
        cy,
        add_w,
        ctrl_h,
        "Add a game...",
        false,
        false,
        true,
        pal,
        scale,
        clip,
    );
    draw_caret_tri(surf, cx + add_w - s(10), cy + ctrl_h - s(8), s(3), false, pal.text_dim, clip);
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: add_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::AddGame(cx, cy + ctrl_h),
    });
    cx += add_w + sp;

    // Settings...
    draw_push_button(
        surf,
        text,
        cx,
        cy,
        set_w,
        ctrl_h,
        "Settings...",
        false,
        false,
        true,
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: set_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::OpenSettings,
    });
    cx += set_w + sp;

    // Refresh icon button
    let ic_sz = s(20);
    draw_ui_icon(
        surf,
        UiIcon::Refresh,
        cx + (ref_w - ic_sz) / 2,
        cy + (ctrl_h - ic_sz) / 2,
        ic_sz,
        pal.text,
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: ref_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::Refresh,
    });

    top_h
}

#[allow(clippy::too_many_arguments)]
fn render_sidebar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let clip = ClipRect::rect(x, y, w, h);
    surf.fill_rect(x, y, w, h, pal.nav);

    // 7 NavList rows
    let row_h = s(40);
    let nav_y0 = y + s(14);
    let nav_icons = [
        UiIcon::NavAll,
        UiIcon::NavRecent,
        UiIcon::NavFavourites,
        UiIcon::NavSteam,
        UiIcon::NavLocal,
        UiIcon::NavRunning,
        UiIcon::NavHidden,
    ];
    let (asc13, _, lh13) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let (asc11, _, lh11) = text.line_metrics(11.0, scale, FontRole::UiBold);

    for (idx, &(key, title)) in VIEWS.iter().enumerate() {
        let ry = nav_y0 + (idx as i32) * row_h;
        let on = st.view == key;
        let hov = st.hover_nav.as_deref() == Some(key);
        if on {
            blend_chamfer_rect(
                surf,
                x + s(8),
                ry + s(3),
                w - s(16),
                row_h - s(6),
                s(7).max(2),
                ChamferCorners::TL_BR,
                pal.accent,
                56,
                clip,
            );
            surf.fill_rect(x + s(8), ry + s(8), s(3), row_h - s(16), pal.accent);
        } else if hov {
            fill_chamfer_rect(
                surf,
                x + s(8),
                ry + s(3),
                w - s(16),
                row_h - s(6),
                s(7).max(2),
                ChamferCorners::TL_BR,
                pal.nav_hover,
                clip,
            );
        }
        let ic_sz = s(20);
        draw_ui_icon(
            surf,
            nav_icons[idx],
            x + s(22),
            ry + (row_h - ic_sz) / 2,
            ic_sz,
            if on { pal.glow } else { pal.text_dim },
            scale,
            clip,
        );
        surf.draw_text(
            text,
            x + s(54),
            ry + (row_h - lh13) / 2 + asc13,
            x + w - s(50),
            title,
            13.0,
            scale,
            if on { FontRole::UiBold } else { FontRole::UiRegular },
            if on { pal.text } else { pal.text_dim },
        );
        let cnt = st
            .scan
            .games
            .iter()
            .filter(|g| library::matches_filter(g, key, "", &st.show_value))
            .count();
        let cnt_s = cnt.to_string();
        let cw = text.measure_width(&cnt_s, 11.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x + w - s(20) - cw,
            ry + (row_h - lh11) / 2 + asc11,
            x + w - s(6),
            &cnt_s,
            11.0,
            scale,
            FontRole::UiBold,
            if on { pal.gold } else { pal.text_faint },
        );
        hits.push(HitRect {
            x,
            y: ry,
            w,
            h: row_h,
            cursor: CursorKind::Pointer,
            action: HitAction::NavItem(key.to_string()),
        });
    }

    // Bottom status & Steam setup actions (laid out bottom-up so always pinned cleanly!)
    let ml = s(20);
    let mr = s(14);
    let inner_w = w - ml - mr;
    let (sasc, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let mut by = y + h - s(14);

    // Steam summary line
    let steam_summary = crate::library::steam_summary_text(&st.scan.steam);
    let sum_lines = wrap_lines(text, &steam_summary, inner_w, 11.0, scale, FontRole::UiRegular, 3);
    let sum_h = (sum_lines.len() as i32) * (slh + s(2));
    by -= sum_h;
    for (i, ln) in sum_lines.iter().enumerate() {
        surf.draw_text(
            text,
            x + ml,
            by + (i as i32) * (slh + s(2)) + sasc,
            x + w - mr,
            ln,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_faint,
        );
    }

    let has_steam_root = st.scan.steam.root.is_some();
    let has_steam_games = has_steam_root && st.scan.games.iter().any(|g| g.source == "steam");
    let steam_all = st.settings.steam_options_all;
    let has_recs = !st.steam_records.is_empty();
    let btn_h = s(30);

    // Connect Steam library button
    if has_steam_root {
        by -= btn_h + s(6);
        let lbl = if st.settings.steam_online {
            "Steam library: connected ✓"
        } else {
            "Connect Steam library..."
        };
        draw_push_button(surf, text, x + ml, by, inner_w, btn_h, lbl, false, false, true, pal, scale, clip);
        hits.push(HitRect {
            x: x + ml,
            y: by,
            w: inner_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::ConnectSteamBtn,
        });
    }

    // Undo Steam setup button
    if has_steam_games && (steam_all || has_recs) {
        by -= btn_h + s(6);
        draw_push_button(
            surf,
            text,
            x + ml,
            by,
            inner_w,
            btn_h,
            "Undo Steam setup",
            false,
            false,
            true,
            pal,
            scale,
            clip,
        );
        hits.push(HitRect {
            x: x + ml,
            y: by,
            w: inner_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SteamUndoBtn,
        });
    }

    // Set up Steam games button
    if has_steam_games && !steam_all {
        by -= btn_h + s(6);
        draw_push_button(
            surf,
            text,
            x + ml,
            by,
            inner_w,
            btn_h,
            "Set up Steam games",
            false,
            false,
            true,
            pal,
            scale,
            clip,
        );
        hits.push(HitRect {
            x: x + ml,
            y: by,
            w: inner_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SteamSetupBtn,
        });
    }

    // Steam games status text
    if has_steam_games {
        let st_txt = if steam_all {
            "Steam games: set up automatically ✓"
        } else if has_recs {
            "Steam games: some set up"
        } else {
            "Steam games: not set up"
        };
        let lines = wrap_lines(text, st_txt, inner_w, 11.0, scale, FontRole::UiRegular, 2);
        let lh_tot = (lines.len() as i32) * (slh + s(2));
        by -= lh_tot + s(8);
        for (i, ln) in lines.iter().enumerate() {
            surf.draw_text(
                text,
                x + ml,
                by + (i as i32) * (slh + s(2)) + sasc,
                x + w - mr,
                ln,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
    }

    // Links status (Game Mode / Presets / Overlay HUD)
    let mut parts = Vec::new();
    if st.links.has_gamemode {
        parts.push(format!(
            "Game Mode: {}",
            if st.links.gamemode_on { "on" } else { "off" }
        ));
    }
    if st.links.has_presets {
        parts.push(format!("Presets: {}", st.links.presets.len()));
    }
    if st.links.has_overlay {
        parts.push(format!(
            "Overlay HUD: {}",
            st.links.hud.as_deref().unwrap_or("n/a")
        ));
    }
    let links_txt = if parts.is_empty() {
        "Game Mode, Presets and the overlay are not installed".into()
    } else {
        parts.join("\n")
    };
    let l_lines = wrap_lines(text, &links_txt, inner_w, 11.0, scale, FontRole::UiRegular, 4);
    let l_h = (l_lines.len() as i32) * (slh + s(2));
    by -= l_h + s(10);
    for (i, ln) in l_lines.iter().enumerate() {
        surf.draw_text(
            text,
            x + ml,
            by + (i as i32) * (slh + s(2)) + sasc,
            x + w - mr,
            ln,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_center(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mut cy = y;

    // 1. Optional "SET UP YOUR STEAM GAMES" card
    let has_steam = st.scan.steam.root.is_some() && st.scan.games.iter().any(|g| g.source == "steam");
    let show_setup_card = has_steam && !st.settings.steam_options_all && !st.settings.steam_setup_asked;
    if show_setup_card {
        let card_x = x + s(22);
        let card_w = w - s(44);
        let body = "So the performance overlay (Alt+R), Game Mode and each game's own settings work in your Steam games, the Game Library adds itself to how Steam starts them. Your own Steam settings stay, and new games are set up by themselves. Steam closes for a moment while this is done and opens again. You can undo it at any time.";
        let body_lines = wrap_lines(text, body, card_w - s(40), 12.0, scale, FontRole::UiRegular, 5);
        let (h_asc, _, h_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
        let (b_asc, _, b_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let btn_h = s(30);
        let card_h = s(16) + h_lh + s(8) + (body_lines.len() as i32) * (b_lh + s(2)) + s(10) + btn_h + s(16);
        let card_y = cy + s(18);
        let card_clip = ClipRect::rect(x, y, w, h);
        draw_esports_card(surf, card_x, card_y, card_w, card_h, scale, pal, true, card_clip);

        draw_spaced_text(
            surf,
            text,
            card_x + s(20),
            card_y + s(16) + h_asc,
            card_x + card_w - s(20),
            "SET UP YOUR STEAM GAMES",
            14.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        let mut ty = card_y + s(16) + h_lh + s(8);
        for ln in &body_lines {
            surf.draw_text(
                text,
                card_x + s(20),
                ty + b_asc,
                card_x + card_w - s(20),
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            ty += b_lh + s(2);
        }
        let by = ty + s(10);
        let yes_w = text.measure_width("Set up all games", 12.0, scale, FontRole::UiBold) + s(28);
        let no_w = text.measure_width("Not now", 12.0, scale, FontRole::UiRegular) + s(28);
        draw_push_button(
            surf,
            text,
            card_x + s(20),
            by,
            yes_w,
            btn_h,
            "Set up all games",
            true,
            false,
            true,
            pal,
            scale,
            card_clip,
        );
        hits.push(HitRect {
            x: card_x + s(20),
            y: by,
            w: yes_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SetupCardYes,
        });
        draw_push_button(
            surf,
            text,
            card_x + s(20) + yes_w + s(8),
            by,
            no_w,
            btn_h,
            "Not now",
            false,
            false,
            true,
            pal,
            scale,
            card_clip,
        );
        hits.push(HitRect {
            x: card_x + s(20) + yes_w + s(8),
            y: by,
            w: no_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SetupCardNo,
        });
        cy = card_y + card_h + s(4);
    }

    // 2. Optional "WHAT TO PLAY?" card (R22!)
    if st.picks_open {
        let card_x = x + s(22);
        let card_w = w - s(44);
        let card_y = cy + s(14);
        let card_clip = ClipRect::rect(x, y, w, h);
        let (h_asc, _, h_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
        let (b_asc, _, b_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let (s_asc, _, s_lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let btn_h = s(28);
        let content_h = if st.picks.is_empty() { s(40) } else { s(126) };
        let card_h = s(14) + h_lh + s(10) + content_h + s(10) + btn_h + s(14);
        draw_esports_card(surf, card_x, card_y, card_w, card_h, scale, pal, true, card_clip);

        // Header
        let head_str = "WHAT TO PLAY?";
        let hw = measure_spaced_text(text, head_str, 14.0, scale, FontRole::UiBold, s(2));
        draw_spaced_text(
            surf,
            text,
            card_x + s(20),
            card_y + s(14) + h_asc,
            card_x + card_w - s(20),
            head_str,
            14.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        surf.draw_text(
            text,
            card_x + s(20) + hw + s(12),
            card_y + s(14) + (h_lh - b_lh) / 2 + b_asc,
            card_x + card_w - s(20),
            &st.picks_sub,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        let row_y = card_y + s(14) + h_lh + s(10);
        if st.picks.is_empty() {
            let empty_lines = wrap_lines(
                text,
                "Nothing to pick from here: change the filter, tick the box for games that are not installed, or play something new.",
                card_w - s(36),
                12.0,
                scale,
                FontRole::UiRegular,
                2,
            );
            for (i, ln) in empty_lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    card_x + s(20),
                    row_y + (i as i32) * (b_lh + s(2)) + b_asc,
                    card_x + card_w - s(16),
                    ln,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        } else {
            let inner_w = card_w - s(36);
            let gap = s(14);
            let cap = ((inner_w + gap) / (s(200) + gap)).clamp(1, 5) as usize;
            let count = st.picks.len().min(cap);
            let tile_w = (inner_w - gap * (count as i32 - 1)) / count.max(1) as i32;
            let cov_w = s(56);
            let cov_h = s(84);
            let picks_snapshot = st.picks.clone();

            for (i, pk) in picks_snapshot.iter().take(count).enumerate() {
                let tx = card_x + s(20) + (i as i32) * (tile_w + gap);
                let g_opt = st.scan.games.iter().find(|g| g.id == pk.id);
                // Small chamfered cover
                let cut = s(8).max(2);
                fill_chamfer_rect(surf, tx, row_y, cov_w, cov_h, cut, ChamferCorners::TL_BR, pal.tile_a, card_clip);
                let mut drawn = false;
                if let Some(g) = g_opt {
                    if let Some(ref p) = g.covers.portrait {
                        if let Some(im) = covers.get(p, cov_w as u32, cov_h as u32, CoverMode::Crop, st.sync_covers) {
                            blit_chamfer_image(
                                surf,
                                im,
                                tx,
                                row_y,
                                tx,
                                row_y,
                                cov_w,
                                cov_h,
                                cut,
                                ChamferCorners::TL_BR,
                                card_clip,
                            );
                            drawn = true;
                        }
                    }
                }
                if !drawn {
                    let ini = initials(&pk.name);
                    let iw = measure_spaced_text(text, &ini, 13.0, scale, FontRole::UiBold, s(1));
                    let (ia, _, ilh) = text.line_metrics(13.0, scale, FontRole::UiBold);
                    draw_spaced_text(
                        surf,
                        text,
                        tx + (cov_w - iw) / 2,
                        row_y + (cov_h - ilh) / 2 + ia,
                        tx + cov_w,
                        &ini,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        s(1),
                        pal.chip_text,
                    );
                }
                hits.push(HitRect {
                    x: tx,
                    y: row_y,
                    w: cov_w,
                    h: cov_h,
                    cursor: CursorKind::Pointer,
                    action: HitAction::PickCover(pk.id.clone()),
                });

                // Text & buttons column
                let col_x = tx + cov_w + s(10);
                let col_w = (tile_w - cov_w - s(10)).max(s(80));
                let name_lines = wrap_lines(text, &pk.name, col_w, 12.0, scale, FontRole::UiBold, 2);
                let mut py_t = row_y;
                for ln in &name_lines {
                    surf.draw_text(
                        text,
                        col_x,
                        py_t + b_asc,
                        col_x + col_w,
                        ln,
                        12.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    py_t += b_lh + s(1);
                }
                let why_lines = wrap_lines(text, &pk.why, col_w, 11.0, scale, FontRole::UiRegular, 2);
                for ln in &why_lines {
                    surf.draw_text(
                        text,
                        col_x,
                        py_t + s_asc,
                        col_x + col_w,
                        ln,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    py_t += s_lh + s(1);
                }
                let p_lbl = if pk.installed { "Play" } else { "Install" };
                let pb_w = s(88).min(col_w);
                let sb_w = s(98).min(col_w);
                let pb_y = row_y + content_h - btn_h * 2 - s(4);
                let sb_y = row_y + content_h - btn_h;
                draw_push_button(surf, text, col_x, pb_y, pb_w, btn_h, p_lbl, true, false, true, pal, scale, card_clip);
                hits.push(HitRect {
                    x: col_x,
                    y: pb_y,
                    w: pb_w,
                    h: btn_h,
                    cursor: CursorKind::Pointer,
                    action: HitAction::PickPlay(pk.id.clone()),
                });
                draw_push_button(surf, text, col_x, sb_y, sb_w, btn_h, "Not this one", false, false, true, pal, scale, card_clip);
                hits.push(HitRect {
                    x: col_x,
                    y: sb_y,
                    w: sb_w,
                    h: btn_h,
                    cursor: CursorKind::Pointer,
                    action: HitAction::PickSnooze(pk.id.clone()),
                });
            }
        }

        // Bottom bar: R22 checkbox + Shuffle again + Close
        let bot_y = card_y + card_h - s(14) - btn_h;
        let cb_sz = s(16);
        let cb_y = bot_y + (btn_h - cb_sz) / 2;
        draw_checkbox(surf, card_x + s(20), cb_y, cb_sz, st.settings.pick_not_installed, pal, scale, card_clip);
        let cb_lbl = "Also games that are not installed";
        surf.draw_text(
            text,
            card_x + s(20) + cb_sz + s(8),
            bot_y + (btn_h - b_lh) / 2 + b_asc,
            card_x + card_w - s(200),
            cb_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let cb_w = cb_sz + s(12) + text.measure_width(cb_lbl, 12.0, scale, FontRole::UiRegular);
        hits.push(HitRect {
            x: card_x + s(20),
            y: bot_y,
            w: cb_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::PickToggleNotInstalled,
        });

        let cl_w = text.measure_width("Close", 12.0, scale, FontRole::UiRegular) + s(28);
        let sh_w = text.measure_width("Shuffle again", 12.0, scale, FontRole::UiRegular) + s(28);
        let cl_x = card_x + card_w - s(16) - cl_w;
        let sh_x = cl_x - s(8) - sh_w;
        draw_push_button(surf, text, sh_x, bot_y, sh_w, btn_h, "Shuffle again", false, false, true, pal, scale, card_clip);
        hits.push(HitRect {
            x: sh_x,
            y: bot_y,
            w: sh_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::PickShuffle,
        });
        draw_push_button(surf, text, cl_x, bot_y, cl_w, btn_h, "Close", false, false, true, pal, scale, card_clip);
        hits.push(HitRect {
            x: cl_x,
            y: bot_y,
            w: cl_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::PickClose,
        });
        cy = card_y + card_h + s(4);
    }

    // 3. Optional owned hint
    if st.show_value != "installed" && !st.settings.steam_online && st.scan.steam.root.is_some() {
        let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let hint = "Steam games used on this PC. Connect your Steam library (bottom left) for the full list.";
        surf.draw_text(
            text,
            x + s(22),
            cy + s(10) + asc,
            x + w - s(22),
            hint,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += lh + s(14);
    }

    // 4. Main Games View (Tile Grid OR Dense List View)
    let view_y = cy;
    let view_h = (y + h - view_y).max(1);
    if st.settings.layout == "list" {
        render_game_list(surf, text, covers, st, pal, scale, x, view_y, w, view_h, hits);
    } else {
        render_game_grid(surf, text, covers, st, pal, scale, x, view_y, w, view_h, hits);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_game_grid(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sb_w = s(SCROLLBAR_W);
    let inner_w = (w - sb_w).max(s(120));
    let clip = ClipRect::rect(x, y, inner_w, h);

    if st.visible_cache.is_empty() {
        st.grid_max_scroll = 0;
        st.grid_scroll = 0;
        let msg = if !st.search_text.is_empty() {
            format!("No game matches “{}”.", st.search_text)
        } else if st.show_value == "not_installed" {
            "Every Steam game this PC knows is installed.".into()
        } else if st.view == "all" {
            crate::library::empty_library_text(&st.scan.steam, &st.scan.games_dir)
        } else {
            format!("Nothing in {}.", store::view_title(&st.view))
        };
        let lines = wrap_lines(text, &msg, inner_w - s(40), 14.0, scale, FontRole::UiRegular, 4);
        let (asc, _, lh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        for (i, ln) in lines.iter().enumerate() {
            let lw = text.measure_width(ln, 14.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                x + (inner_w - lw) / 2,
                y + s(40) + (i as i32) * (lh + s(4)) + asc,
                x + inner_w - s(20),
                ln,
                14.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
        return;
    }

    let (tw_l, th_l) = match st.settings.tile_size.as_str() {
        "small" => (124, 186),
        "medium" => (154, 231),
        _ => (184, 276),
    };
    let tw = s(tw_l);
    let th = s(th_l);
    let gap = s(18);
    let margin = s(22);
    let label_h = s(46);
    let cols = ((inner_w - 2 * margin + gap) / (tw + gap)).max(1);
    st.visible_cols = cols;
    let rows = ((st.visible_cache.len() as i32) + cols - 1) / cols;
    let total_h = 2 * margin + rows * (th + label_h + gap);
    st.grid_max_scroll = (total_h - h).max(0);
    st.grid_scroll = st.grid_scroll.clamp(0, st.grid_max_scroll);

    let cut = s(14).max(2);
    let now = store::now_unix();
    let (n_asc, _, n_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (sub_asc, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let (pt_asc, _, pt_lh) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let (ini_asc, _, ini_lh) = text.line_metrics(34.0, scale, FontRole::UiBold);
    let (fb_asc, _, fb_lh) = text.line_metrics(12.0, scale, FontRole::UiBold);

    for (slot, &gi) in st.visible_cache.iter().enumerate() {
        let row = (slot as i32) / cols;
        let col = (slot as i32) % cols;
        let tx = x + margin + col * (tw + gap);
        let ty = y + margin + row * (th + label_h + gap) - st.grid_scroll;
        if ty + th + label_h + s(8) < y || ty - s(8) > y + h {
            continue;
        }
        let g = &st.scan.games[gi];
        let sel = st.selected_id.as_deref() == Some(g.id.as_str());
        let hov = st.hover_tile.as_deref() == Some(g.id.as_str());

        if sel {
            draw_tile_glow(surf, tx, ty, tw, th, cut, scale, pal.glow, clip);
        }

        // Tile cover art or gradient fallback
        let mut drew_art = false;
        if let Some(ref p) = g.covers.portrait {
            if let Some(im) = covers.get(p, tw as u32, th as u32, CoverMode::Crop, st.sync_covers) {
                blit_chamfer_image(surf, im, tx, ty, tx, ty, tw, th, cut, ChamferCorners::TL_BR, clip);
                drew_art = true;
            }
        }
        if !drew_art {
            fill_chamfer_grad_v(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, pal.tile_a, pal.tile_b, clip);
            let wide = g.covers.header.as_ref().or(g.covers.hero.as_ref());
            let mut drew_wide = false;
            if let Some(wp) = wide {
                let wh = ((tw as f32) * 0.47).round() as u32;
                if let Some(wim) = covers.get(wp, tw as u32, wh, CoverMode::Crop, st.sync_covers) {
                    let wy = ty + (th - wim.h as i32) / 2;
                    blit_chamfer_image(surf, wim, tx, wy, tx, ty, tw, th, cut, ChamferCorners::TL_BR, clip);
                    drew_wide = true;
                }
            }
            if !drew_wide {
                let mut drew_icon = false;
                if let Some(ref ip) = g.covers.icon {
                    let side = ((tw as f32) * 0.46).round() as u32;
                    if let Some(iim) = covers.get(ip, side, side, CoverMode::Fit, st.sync_covers) {
                        let ix = tx + (tw - iim.w as i32) / 2;
                        let iy = ty + ((th as f32) * 0.31).round() as i32 - (iim.h as i32) / 2;
                        blit_chamfer_image(surf, iim, ix, iy, tx, ty, tw, th, cut, ChamferCorners::TL_BR, clip);
                        drew_icon = true;
                    }
                }
                if !drew_icon {
                    let ini = initials(&g.name);
                    let iw = measure_spaced_text(text, &ini, 34.0, scale, FontRole::UiBold, s(3));
                    let box_h = ((th as f32) * 0.62).round() as i32;
                    let iy = ty + (box_h - ini_lh) / 2 + ini_asc;
                    if iy - ini_asc >= clip.y0 && iy <= clip.y1 {
                        draw_spaced_text(
                            surf,
                            text,
                            tx + (tw - iw) / 2,
                            iy,
                            tx + tw - s(4),
                            &ini,
                            34.0,
                            scale,
                            FontRole::UiBold,
                            s(3),
                            pal.tile_gold,
                        );
                    }
                }
                let fb_lines = wrap_lines(text, &g.name, tw - s(20), 12.0, scale, FontRole::UiBold, 3);
                let mut fy = ty + ((th as f32) * 0.58).round() as i32;
                for ln in &fb_lines {
                    let lw = text.measure_width(ln, 12.0, scale, FontRole::UiBold);
                    if fy >= clip.y0 && fy + fb_lh <= clip.y1 {
                        surf.draw_text(
                            text,
                            tx + (tw - lw) / 2,
                            fy + fb_asc,
                            tx + tw - s(8),
                            ln,
                            12.0,
                            scale,
                            FontRole::UiBold,
                            (0xcf, 0xd8, 0xe6),
                        );
                    }
                    fy += fb_lh + s(2);
                }
            }
        }

        // Not installed: dimmed 55%
        if !g.installed && !g.installing {
            blend_chamfer_rect(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, pal.window, 140, clip);
        }

        // Bottom dark shade for playtime / star
        blend_chamfer_shade_v(
            surf,
            tx,
            ty,
            tw,
            th,
            cut,
            ChamferCorners::TL_BR,
            th - s(60),
            0,
            150,
            clip,
        );

        // Badges
        let bx = tx + s(8);
        let by = ty + s(8);
        let src_badge = g.source_badge();
        if !src_badge.is_empty() {
            draw_chip(
                surf,
                text,
                bx,
                by,
                src_badge,
                pal.chip_text,
                pal.chip,
                Some((0x2a, 0x38, 0x50)),
                scale,
                clip,
            );
        }
        if g.running {
            let bw = measure_spaced_text(text, "RUNNING", 9.0, scale, FontRole::UiBold, s(1)) + s(10);
            draw_chip(
                surf,
                text,
                tx + tw - s(8) - bw,
                by,
                "RUNNING",
                (0x06, 0x14, 0x0c),
                pal.running,
                None,
                scale,
                clip,
            );
        } else if g.installing {
            let lbl = match g.progress {
                Some(pr) => format!("INSTALLING {}%", (pr * 100.0) as i32),
                None => "INSTALLING".into(),
            };
            let bw = measure_spaced_text(text, &lbl, 9.0, scale, FontRole::UiBold, s(1)) + s(10);
            draw_chip(
                surf,
                text,
                tx + tw - s(8) - bw,
                by,
                &lbl,
                (255, 255, 255),
                pal.accent_text_bg,
                None,
                scale,
                clip,
            );
        } else if g.installed && !g.available {
            let bw = measure_spaced_text(text, "OFFLINE", 9.0, scale, FontRole::UiBold, s(1)) + s(10);
            draw_chip(
                surf,
                text,
                tx + tw - s(8) - bw,
                by,
                "OFFLINE",
                (255, 255, 255),
                pal.danger,
                None,
                scale,
                clip,
            );
        }

        if g.favourite {
            let st_sz = s(20);
            draw_ui_icon(
                surf,
                UiIcon::StarFilled,
                tx + tw - st_sz - s(10),
                ty + th - st_sz - s(10),
                st_sz,
                pal.tile_gold,
                scale,
                clip,
            );
        }
        if g.playtime > 0 {
            let pt_s = store::fmt_playtime_short(g.playtime);
            let py_b = ty + th - s(28) + (s(22) - pt_lh) / 2 + pt_asc;
            if py_b - pt_asc >= clip.y0 && py_b <= clip.y1 {
                surf.draw_text(
                    text,
                    tx + s(10),
                    py_b,
                    tx + tw - s(32),
                    &pt_s,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    (255, 255, 255),
                );
            }
        }

        // Tile border + selected gold corner tick
        if sel {
            stroke_chamfer_rect(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, s(3), pal.accent, 255, clip);
            draw_gold_corner_tick(surf, tx, ty, tw, th, cut, scale, pal.gold, clip);
        } else if hov {
            stroke_chamfer_rect(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, s(2), pal.hover_tile, 255, clip);
        } else {
            stroke_chamfer_rect(
                surf,
                tx,
                ty,
                tw,
                th,
                cut,
                ChamferCorners::TL_BR,
                s(1).max(1),
                pal.card_border,
                255,
                clip,
            );
        }

        // Name & last played below tile
        let name_y = ty + th + s(6);
        if name_y >= clip.y0 && name_y + n_lh <= clip.y1 {
            let el = text.elide_right(&g.name, tw, 13.0, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                tx,
                name_y + n_asc,
                tx + tw,
                &el,
                13.0,
                scale,
                FontRole::UiBold,
                if sel || hov { pal.text } else { pal.text_dim },
            );
        }
        let sub_y = name_y + n_lh + s(2);
        if sub_y >= clip.y0 && sub_y + s(16) <= clip.y1 {
            let sub = g.last_played_subtitle(now);
            let el = text.elide_right(&sub, tw, 11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                tx,
                sub_y + sub_asc,
                tx + tw,
                &el,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_faint,
            );
        }

        // Register clickable area clipped to viewport
        let hy0 = ty.max(y);
        let hy1 = (ty + th + label_h).min(y + h);
        if hy0 < hy1 {
            hits.push(HitRect {
                x: tx,
                y: hy0,
                w: tw,
                h: hy1 - hy0,
                cursor: CursorKind::Pointer,
                action: HitAction::GridTile(g.id.clone()),
            });
        }
    }

    // Vertical scrollbar
    draw_scrollbar(
        surf,
        x + w - sb_w,
        y,
        sb_w,
        h,
        st.grid_scroll,
        st.grid_max_scroll,
        total_h,
        pal,
        scale,
        hits,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_game_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sb_w = s(SCROLLBAR_W);
    let inner_w = (w - sb_w).max(s(240));
    let hdr_h = s(28);
    let row_h = s(30);

    // Column widths matching `gamelist.py` (Source 130, Status 130, Size 90, Last played 120, Play time 110; Name stretches)
    let fixed_cols = [
        ("source", "Source", s(112), false),
        ("state", "Status", s(134), false),
        ("size", "Size", s(82), true),
        ("last", "Last played", s(106), false),
        ("time", "Play time", s(96), true),
    ];
    let fixed_sum: i32 = fixed_cols.iter().map(|c| c.2).sum();
    let name_w = (inner_w - fixed_sum).max(s(140));

    // Header row
    surf.fill_rect(x, y, inner_w, hdr_h, pal.nav);
    surf.fill_rect(x, y + hdr_h - s(1).max(1), inner_w, s(1).max(1), pal.gold_line);
    let (h_asc, _, h_lh) = text.line_metrics(11.5, scale, FontRole::UiBold);
    let cols_all: Vec<(&str, &str, i32, bool)> = std::iter::once(("name", "Name", name_w, false))
        .chain(fixed_cols.iter().copied())
        .collect();
    let mut cx = x;
    for &(ckey, clbl, cw, right_align) in &cols_all {
        let mut lbl = clbl.to_string();
        if st.list_sort_col == ckey {
            lbl.push_str(if st.list_sort_desc { " ▾" } else { " ▴" });
        }
        let tw = text.measure_width(&lbl, 11.5, scale, FontRole::UiBold);
        let tx = if right_align {
            cx + cw - s(8) - tw
        } else {
            cx + s(8)
        };
        surf.draw_text(
            text,
            tx,
            y + (hdr_h - h_lh) / 2 + h_asc,
            cx + cw - s(4),
            &lbl,
            11.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        surf.fill_rect(cx + cw - 1, y, 1, hdr_h - 1, pal.line);
        hits.push(HitRect {
            x: cx,
            y,
            w: cw,
            h: hdr_h,
            cursor: CursorKind::Pointer,
            action: HitAction::ListHeader(ckey.to_string()),
        });
        cx += cw;
    }

    let body_y = y + hdr_h;
    let body_h = (h - hdr_h).max(1);
    let clip = ClipRect::rect(x, body_y, inner_w, body_h);
    let total_h = (st.visible_cache.len() as i32) * row_h;
    st.grid_max_scroll = (total_h - body_h).max(0);
    st.grid_scroll = st.grid_scroll.clamp(0, st.grid_max_scroll);

    if st.visible_cache.is_empty() {
        let (asc, _, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        let msg = "No games here.";
        let lw = text.measure_width(msg, 14.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + (inner_w - lw) / 2,
            body_y + s(40) + asc,
            x + inner_w - s(20),
            msg,
            14.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        return;
    }

    let (r_asc, _, r_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (i_asc, _, i_lh) = text.line_metrics(8.5, scale, FontRole::UiBold);
    let ic_px = s(20);

    let first_row = (st.grid_scroll / row_h).max(0) as usize;
    let max_rows = (body_h / row_h + 2) as usize;

    for row_idx in first_row..(first_row + max_rows).min(st.visible_cache.len()) {
        let gi = st.visible_cache[row_idx];
        let g = &st.scan.games[gi];
        let ry = body_y + (row_idx as i32) * row_h - st.grid_scroll;
        if ry + row_h <= body_y || ry >= body_y + body_h {
            continue;
        }
        let sel = st.selected_id.as_deref() == Some(g.id.as_str());
        let hov = st.hover_tile.as_deref() == Some(g.id.as_str());
        let bg = if sel {
            pal.accent
        } else if hov {
            pal.nav_hover
        } else if row_idx % 2 == 1 {
            pal.panel
        } else {
            pal.window
        };
        let fill_y0 = ry.max(body_y);
        let fill_y1 = (ry + row_h).min(body_y + body_h);
        surf.fill_rect(x, fill_y0, inner_w, fill_y1 - fill_y0, bg);

        let name_fg = if sel {
            (255, 255, 255)
        } else if !g.installed || !g.available {
            pal.text_faint
        } else {
            pal.text
        };
        let dim_fg = if sel {
            (255, 255, 255)
        } else if !g.installed || !g.available {
            pal.text_faint
        } else {
            pal.text_dim
        };
        let state_fg = if sel {
            (255, 255, 255)
        } else if g.running {
            pal.running
        } else {
            name_fg
        };

        // Small 20x20 icon or initials square
        let ix = x + s(6);
        let iy = ry + (row_h - ic_px) / 2;
        let mut drew_ic = false;
        if let Some(ref p) = g.covers.icon.as_ref().or(g.covers.portrait.as_ref()) {
            let mode = if g.covers.icon.is_some() {
                CoverMode::Fit
            } else {
                CoverMode::Crop
            };
            if let Some(im) = covers.get(p, ic_px as u32, ic_px as u32, mode, st.sync_covers) {
                blit_image_clipped(
                    surf,
                    im,
                    ix + (ic_px - im.w as i32) / 2,
                    iy + (ic_px - im.h as i32) / 2,
                    clip,
                );
                drew_ic = true;
            }
        }
        if !drew_ic && iy >= body_y && iy + ic_px <= body_y + body_h {
            surf.fill_rect(ix, iy, ic_px, ic_px, pal.tile_a);
            let ini = initials(&g.name);
            let iw = text.measure_width(&ini, 8.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ix + (ic_px - iw) / 2,
                iy + (ic_px - i_lh) / 2 + i_asc,
                ix + ic_px,
                &ini,
                8.5,
                scale,
                FontRole::UiBold,
                (255, 255, 255),
            );
        }

        let base_y = ry + (row_h - r_lh) / 2 + r_asc;
        if base_y - r_asc >= body_y && base_y <= body_y + body_h {
            let el_name = text.elide_right(&g.name, name_w - ic_px - s(16), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                ix + ic_px + s(8),
                base_y,
                x + name_w - s(4),
                &el_name,
                12.0,
                scale,
                FontRole::UiRegular,
                name_fg,
            );
            let mut ccx = x + name_w;
            let vals = [
                (g.source_list_label().to_string(), dim_fg, false, fixed_cols[0].2),
                (g.state_list_label().to_string(), state_fg, false, fixed_cols[1].2),
                (store::fmt_size(g.size), dim_fg, true, fixed_cols[2].2),
                (
                    if g.last_played > 0 {
                        store::fmt_date(g.last_played)
                    } else if g.is_installed() {
                        "never".into()
                    } else {
                        String::new()
                    },
                    dim_fg,
                    false,
                    fixed_cols[3].2,
                ),
                (store::fmt_playtime_list(g.playtime), dim_fg, true, fixed_cols[4].2),
            ];
            for (val, col_fg, ralign, cw) in vals {
                let tw = text.measure_width(&val, 12.0, scale, FontRole::UiRegular);
                let tx = if ralign {
                    ccx + cw - s(8) - tw
                } else {
                    ccx + s(8)
                };
                surf.draw_text(
                    text,
                    tx,
                    base_y,
                    ccx + cw - s(4),
                    &val,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    col_fg,
                );
                ccx += cw;
            }
        }

        hits.push(HitRect {
            x,
            y: fill_y0,
            w: inner_w,
            h: fill_y1 - fill_y0,
            cursor: CursorKind::Pointer,
            action: HitAction::ListRow(g.id.clone()),
        });
    }

    draw_scrollbar(
        surf,
        x + w - sb_w,
        body_y,
        sb_w,
        body_h,
        st.grid_scroll,
        st.grid_max_scroll,
        total_h,
        pal,
        scale,
        hits,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_panel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sb_w = s(SCROLLBAR_W);
    let inner_w_area = (w - sb_w).max(s(200));
    surf.fill_rect(x, y, w, h, pal.panel);
    let clip = ClipRect::rect(x, y, inner_w_area, h);

    let Some(g) = st.selected_game().cloned() else {
        st.panel_max_scroll = 0;
        st.panel_scroll = 0;
        return;
    };
    let prof = st.profile_of(&g.id);
    let plan: LaunchPlan = library::build_plan(&g, &prof, &st.links);
    let pending_apply = g.source == "steam" && !g.appid.is_empty() && st.pending_steam.contains(&g.appid);

    let pad = s(18);
    let cx = x + pad;
    let cw = inner_w_area - pad * 2;
    let mut py = y + pad - st.panel_scroll;
    let start_y = py;

    // 1. Hero Banner (210px tall, BR 18px chamfer, gold bottom line)
    let hero_h = s(210);
    let hero_cut = s(18).max(2);
    let hero_src = g
        .covers
        .hero
        .as_ref()
        .or(g.covers.header.as_ref())
        .or(g.covers.portrait.as_ref());
    let mut drew_hero = false;
    if let Some(hp) = hero_src {
        if let Some(him) = covers.get(hp, cw as u32, hero_h as u32, CoverMode::Crop, st.sync_covers) {
            blit_chamfer_image(surf, him, cx, py, cx, py, cw, hero_h, hero_cut, ChamferCorners::BR, clip);
            drew_hero = true;
        }
    }
    if !drew_hero {
        fill_carbon_weave(surf, cx, py, cw, hero_h, scale, pal, clip.intersect(ClipRect::rect(cx, py, cw, hero_h)));
        // Cut BR triangle with panel background
        for yr in (hero_h - hero_cut)..hero_h {
            let cut_w = hero_cut - (hero_h - 1 - yr);
            let gy = py + yr;
            if gy >= clip.y0 && gy < clip.y1 {
                surf.fill_rect(cx + cw - cut_w, gy, cut_w, 1, pal.panel);
            }
        }
    }
    blend_chamfer_shade_v(surf, cx, py, cw, hero_h, hero_cut, ChamferCorners::BR, 0, 10, 200, clip);

    // Logo or uppercase bold title on Hero
    let mut drew_logo = false;
    if let Some(ref lp) = g.covers.logo {
        let lw = ((cw as f32) * 0.6).round() as u32;
        let lh = s(80) as u32;
        if let Some(lim) = covers.get(lp, lw, lh, CoverMode::Fit, st.sync_covers) {
            let lx = cx + s(18);
            let ly = py + hero_h - s(16) - lim.h as i32;
            blit_chamfer_image(surf, lim, lx, ly, cx, py, cw, hero_h, hero_cut, ChamferCorners::BR, clip);
            drew_logo = true;
        }
    }
    if !drew_logo {
        let up = g.name.to_uppercase();
        let (asc, _, lh) = text.line_metrics(22.0, scale, FontRole::UiBold);
        let el = text.elide_right(&up, cw - s(36), 22.0, scale, FontRole::UiBold);
        let ty = py + hero_h - s(16) - lh + asc;
        if ty - asc >= clip.y0 && ty <= clip.y1 {
            draw_spaced_text(
                surf,
                text,
                cx + s(18),
                ty,
                cx + cw - s(18),
                &el,
                22.0,
                scale,
                FontRole::UiBold,
                s(2),
                (255, 255, 255),
            );
        }
    }
    // Gold line along hero bottom
    let gl_h = s(2).max(1);
    let gl_y = py + hero_h - gl_h;
    if gl_y >= clip.y0 && gl_y + gl_h <= clip.y1 {
        surf.fill_rect(cx, gl_y, cw - hero_cut, gl_h, pal.gold_line);
    }
    py += hero_h + s(14);

    // 2. Big Gold PLAY / APPLY & PLAY / INSTALL button + Favourite button
    let play_h = s(52);
    let fav_w = s(84);
    let play_w = cw - fav_w - s(10);
    let (play_mode, play_label) = if g.running {
        ("running", "RUNNING".to_string())
    } else if g.installing {
        let l = match g.progress {
            Some(pr) => format!("INSTALLING {} %", (pr * 100.0) as i32),
            None => "INSTALLING".into(),
        };
        ("off", l)
    } else if !g.installed && g.source == "steam" {
        ("install", "INSTALL".into())
    } else if g.needs_setup {
        ("setup", "SET UP".into())
    } else if !g.available {
        ("off", "NOT AVAILABLE".into())
    } else if pending_apply {
        ("play", "APPLY & PLAY".into())
    } else {
        ("play", "PLAY".into())
    };
    let play_cut = s(14).max(2);
    let play_fg = match play_mode {
        "running" => {
            fill_chamfer_rect(surf, cx, py, play_w, play_h, play_cut, ChamferCorners::TL_BR, pal.running, clip);
            (0x06, 0x14, 0x0c)
        }
        "off" => {
            fill_chamfer_rect(surf, cx, py, play_w, play_h, play_cut, ChamferCorners::TL_BR, pal.line, clip);
            pal.text_faint
        }
        _ => {
            let top = if st.hover_play { pal.play_hover } else { pal.play_top };
            fill_chamfer_grad_v(surf, cx, py, play_w, play_h, play_cut, ChamferCorners::TL_BR, top, pal.play_bottom, clip);
            pal.gold_text
        }
    };
    let (p_asc, _, p_lh) = text.line_metrics(17.0, scale, FontRole::UiBold);
    let p_sp = s(2).max(1);
    let p_tw = measure_spaced_text(text, &play_label, 17.0, scale, FontRole::UiBold, p_sp);
    let show_icon = matches!(play_mode, "play" | "running");
    let p_ic_sz = s(24);
    let p_iw = if show_icon { p_ic_sz + s(10) } else { 0 };
    let px_start = cx + (play_w - p_tw - p_iw) / 2;
    if show_icon {
        draw_ui_icon(
            surf,
            UiIcon::Play,
            px_start,
            py + (play_h - p_ic_sz) / 2,
            p_ic_sz,
            play_fg,
            scale,
            clip,
        );
    }
    let p_base = py + (play_h - p_lh) / 2 + p_asc;
    if p_base - p_asc >= clip.y0 && p_base <= clip.y1 {
        draw_spaced_text(
            surf,
            text,
            px_start + p_iw,
            p_base,
            cx + play_w - s(8),
            &play_label,
            17.0,
            scale,
            FontRole::UiBold,
            p_sp,
            play_fg,
        );
    }
    if py + play_h > y && py < y + h {
        hits.push(HitRect {
            x: cx,
            y: py.max(y),
            w: play_w,
            h: (py + play_h).min(y + h) - py.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::PlayBtn,
        });
    }

    let fav_h = s(32);
    let fav_y = py + (play_h - fav_h) / 2;
    let fav_x = cx + play_w + s(10);
    draw_push_button(
        surf,
        text,
        fav_x,
        fav_y,
        fav_w,
        fav_h,
        "Favourite",
        false,
        prof.favourite,
        true,
        pal,
        scale,
        clip,
    );
    if fav_y + fav_h > y && fav_y < y + h {
        hits.push(HitRect {
            x: fav_x,
            y: fav_y.max(y),
            w: fav_w,
            h: (fav_y + fav_h).min(y + h) - fav_y.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FavToggle,
        });
    }
    py += play_h + s(12);

    // 3. Play note (amber)
    let mut notes = plan.notes.clone();
    if pending_apply {
        notes.retain(|n| !n.contains("Use Game Library settings for this game"));
    }
    let (n_asc, _, n_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    if !notes.is_empty() {
        let joined = notes.join("\n");
        let nlines = wrap_lines(text, &joined, cw, 12.0, scale, FontRole::UiRegular, 4);
        for ln in &nlines {
            if py >= clip.y0 && py + n_lh <= clip.y1 {
                surf.draw_text(text, cx, py + n_asc, cx + cw, ln, 12.0, scale, FontRole::UiRegular, pal.note);
            }
            py += n_lh + s(2);
        }
        py += s(8);
    }

    // 4. R23 Pending Steam notice + "Close Steam and apply" button
    if pending_apply && st.scan.steam.running {
        let btn_lbl = "Close Steam and apply";
        let bw = text.measure_width(btn_lbl, 12.0, scale, FontRole::UiRegular) + s(24);
        let bh = s(30);
        let msg = "The performance overlay and per-game settings apply after Steam is closed once.";
        let mlines = wrap_lines(text, msg, (cw - bw - s(10)).max(s(120)), 12.0, scale, FontRole::UiRegular, 3);
        let mh = ((mlines.len() as i32) * (n_lh + s(2))).max(bh);
        for (i, ln) in mlines.iter().enumerate() {
            let ly = py + (i as i32) * (n_lh + s(2));
            if ly >= clip.y0 && ly + n_lh <= clip.y1 {
                surf.draw_text(text, cx, ly + n_asc, cx + cw - bw - s(8), ln, 12.0, scale, FontRole::UiRegular, pal.note);
            }
        }
        let bx = cx + cw - bw;
        draw_push_button(surf, text, bx, py, bw, bh, btn_lbl, false, false, true, pal, scale, clip);
        if py + bh > y && py < y + h {
            hits.push(HitRect {
                x: bx,
                y: py.max(y),
                w: bw,
                h: (py + bh).min(y + h) - py.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::PendingApplyBtn,
            });
        }
        py += mh + s(12);
    }

    // 5. Stats Row: PLAY TIME | LAST PLAYED | TWO WEEKS (Steam) | SIZE
    let (sl_asc, _, sl_lh) = text.line_metrics(9.0, scale, FontRole::UiBold);
    let (sv_asc, _, sv_lh) = text.line_metrics(15.0, scale, FontRole::UiBold);
    let mut stat_items: Vec<(&str, String)> = vec![
        ("PLAY TIME", store::fmt_playtime_full(g.playtime)),
        (
            "LAST PLAYED",
            if g.last_played > 0 {
                store::fmt_date(g.last_played)
            } else {
                "Never".into()
            },
        ),
    ];
    if g.source == "steam" {
        stat_items.push(("TWO WEEKS", store::fmt_playtime_2wks(g.playtime_2wks)));
    }
    stat_items.push((
        "SIZE",
        if g.size > 0 {
            store::fmt_size(g.size)
        } else {
            "-".into()
        },
    ));
    let mut sx = cx;
    for (lbl, val) in &stat_items {
        let lw = measure_spaced_text(text, lbl, 9.0, scale, FontRole::UiBold, s(1));
        let vw = text.measure_width(val, 15.0, scale, FontRole::UiBold);
        if py >= clip.y0 && py + sl_lh + s(2) + sv_lh <= clip.y1 {
            draw_spaced_text(
                surf,
                text,
                sx,
                py + sl_asc,
                cx + cw,
                lbl,
                9.0,
                scale,
                FontRole::UiBold,
                s(1),
                pal.text_dim,
            );
            surf.draw_text(
                text,
                sx,
                py + sl_lh + s(2) + sv_asc,
                cx + cw,
                val,
                15.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
        }
        sx += lw.max(vw) + s(18);
    }
    py += sl_lh + s(2) + sv_lh + s(14);

    // 6. Card 1 — PERFORMANCE
    let lbl_col_w = s(134);
    let val_x = cx + s(16) + lbl_col_w;
    let val_w = cw - s(32) - lbl_col_w;
    let row_h = s(29);
    let row_sp = s(8);
    let (_, _, h12_lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let (r12_asc, _, r12_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    let perf_card_h = s(12) + h12_lh + s(10) + 5 * (row_h + row_sp) + s(22) + s(12);
    draw_esports_card(surf, cx, py, cw, perf_card_h, scale, pal, true, clip);

    let mut cy_c = py + s(12);
    draw_section_heading(surf, text, cx + s(16), cy_c, UiIcon::Gauge, "PERFORMANCE", pal, scale, clip);
    cy_c += h12_lh + s(10);

    // Row 1: Game Mode segmented (Leave | On | Off)
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        surf.draw_text(
            text,
            cx + s(16),
            cy_c + (row_h - r12_lh) / 2 + r12_asc,
            val_x - s(8),
            "Game Mode",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let gm_w3 = val_w / 3;
    let gm_ws = [gm_w3, gm_w3, val_w - gm_w3 * 2];
    draw_segmented(
        surf,
        text,
        val_x,
        cy_c,
        &gm_ws,
        row_h,
        &[("default", "Leave"), ("on", "On"), ("off", "Off")],
        &prof.game_mode,
        true,
        pal,
        scale,
        clip,
        |v, rx, ry, rw, rh| {
            if ry + rh > y && ry < y + h {
                hits.push(HitRect {
                    x: rx,
                    y: ry.max(y),
                    w: rw,
                    h: (ry + rh).min(y + h) - ry.max(y),
                    cursor: CursorKind::Pointer,
                    action: HitAction::GmSeg(v.to_string()),
                });
            }
        },
    );
    cy_c += row_h + row_sp;

    // Row 2: CPUs for the game
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        surf.draw_text(
            text,
            cx + s(16),
            cy_c + (row_h - r12_lh) / 2 + r12_asc,
            val_x - s(8),
            "CPUs for the game",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let cpu_lbl = if prof.cpu_mode == "default" {
        match st.links.cpu_mode.as_deref() {
            Some(c) => format!("Leave as it is (now: {c})"),
            None => "Leave as it is".into(),
        }
    } else {
        CPU_MODES
            .iter()
            .find(|(k, _)| *k == prof.cpu_mode)
            .map(|(_, t)| (*t).to_string())
            .unwrap_or_else(|| prof.cpu_mode.clone())
    };
    draw_combo_box(surf, text, val_x, cy_c, val_w, row_h, &cpu_lbl, true, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::CpuCombo(val_x, cy_c + row_h),
        });
    }
    cy_c += row_h + row_sp;

    // Row 3: Frame cap spinbox
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        surf.draw_text(
            text,
            cx + s(16),
            cy_c + (row_h - r12_lh) / 2 + r12_asc,
            val_x - s(8),
            "Frame cap",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let fps_txt = if prof.fps_cap <= 0 {
        "No cap".into()
    } else {
        format!("{} FPS", prof.fps_cap)
    };
    let spin_btn_w = s(22);
    st.fps_rect = (val_x, cy_c, val_w, row_h);
    draw_spinbox(surf, text, val_x, cy_c, val_w, row_h, spin_btn_w, &fps_txt, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        let half_h = row_h / 2;
        hits.push(HitRect {
            x: val_x + val_w - spin_btn_w,
            y: cy_c.max(y),
            w: spin_btn_w,
            h: (cy_c + half_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FpsUp,
        });
        hits.push(HitRect {
            x: val_x + val_w - spin_btn_w,
            y: (cy_c + half_h).max(y),
            w: spin_btn_w,
            h: (cy_c + row_h).min(y + h) - (cy_c + half_h).max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FpsDown,
        });
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w - spin_btn_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FpsField,
        });
    }
    cy_c += row_h + row_sp;

    // Row 4: Performance overlay
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        surf.draw_text(
            text,
            cx + s(16),
            cy_c + (row_h - r12_lh) / 2 + r12_asc,
            val_x - s(8),
            "Performance overlay",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let hud_lbl = if prof.hud == "default" {
        match st.links.hud.as_deref() {
            Some(hname) => format!("Leave as it is (now: {hname})"),
            None => "Leave as it is".into(),
        }
    } else {
        HUD_MODES
            .iter()
            .find(|(k, _)| *k == prof.hud)
            .map(|(_, t)| (*t).to_string())
            .unwrap_or_else(|| prof.hud.clone())
    };
    draw_combo_box(surf, text, val_x, cy_c, val_w, row_h, &hud_lbl, true, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::HudCombo(val_x, cy_c + row_h),
        });
    }
    cy_c += row_h + row_sp;

    // Row 5: Preset at start
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        surf.draw_text(
            text,
            cx + s(16),
            cy_c + (row_h - r12_lh) / 2 + r12_asc,
            val_x - s(8),
            "Preset at start",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let preset_lbl = if prof.preset.is_empty() {
        "None".into()
    } else {
        st.links
            .presets
            .iter()
            .find(|p| p.id == prof.preset)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| prof.preset.clone())
    };
    draw_combo_box(surf, text, val_x, cy_c, val_w, row_h, &preset_lbl, true, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::PresetCombo(val_x, cy_c + row_h),
        });
    }
    cy_c += row_h + row_sp;

    // Row 6: Restore checkbox
    let cb_sz = s(16);
    draw_checkbox(surf, cx + s(16), cy_c + s(2), cb_sz, prof.restore_after, pal, scale, clip);
    if cy_c >= clip.y0 && cy_c + s(22) <= clip.y1 {
        surf.draw_text(
            text,
            cx + s(16) + cb_sz + s(8),
            cy_c + s(2) + (cb_sz - r12_lh) / 2 + r12_asc,
            cx + cw - s(16),
            "Put everything back when the game quits",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    if cy_c + s(24) > y && cy_c < y + h {
        hits.push(HitRect {
            x: cx + s(16),
            y: cy_c.max(y),
            w: cw - s(32),
            h: (cy_c + s(24)).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::RestoreToggle,
        });
    }
    py += perf_card_h + s(14);

    // 7. Card 2 — LAUNCH
    let is_steam = g.source == "steam";
    let adv_h = if st.advanced_open {
        let mut ah = s(10) + s(24) + s(8);
        if g.source == "steam" || g.source == "shortcut" {
            ah += row_h + s(8);
        }
        if plan.launch_option.is_some() {
            ah += row_h + s(46);
        }
        ah += row_h + s(8);
        ah
    } else {
        0
    };
    let launch_card_h = s(14)
        + h12_lh
        + s(10)
        + r12_lh
        + s(10)
        + if is_steam { s(24) + s(8) + r12_lh + s(10) } else { 0 }
        + s(24)
        + adv_h
        + s(16);
    draw_esports_card(surf, cx, py, cw, launch_card_h, scale, pal, true, clip);

    let mut ly = py + s(14);
    draw_section_heading(surf, text, cx + s(16), ly, UiIcon::Rocket, "LAUNCH", pal, scale, clip);
    ly += h12_lh + s(10);

    let starts_with = if g.source == "steam" || g.source == "shortcut" {
        "Steam".to_string()
    } else if !g.launcher.is_empty() {
        std::path::Path::new(&g.launcher)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&g.launcher)
            .to_string()
    } else if !g.exe.is_empty() {
        std::path::Path::new(&g.exe)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&g.exe)
            .to_string()
    } else {
        "Not set up yet".into()
    };
    if ly >= clip.y0 && ly + r12_lh <= clip.y1 {
        surf.draw_text(text, cx + s(16), ly + r12_asc, cx + s(100), "Starts with", 12.0, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, cx + s(96), ly + r12_asc, cx + cw - s(16), &starts_with, 12.0, scale, FontRole::UiRegular, pal.text);
    }
    ly += r12_lh + s(10);

    if is_steam {
        let on = prof.steam_option == "on"
            || (prof.steam_option == "default"
                && (st.settings.steam_options_all || library::has_wrapper(&g)));
        draw_checkbox(surf, cx + s(16), ly + s(2), cb_sz, on, pal, scale, clip);
        if ly >= clip.y0 && ly + s(22) <= clip.y1 {
            surf.draw_text(
                text,
                cx + s(16) + cb_sz + s(6),
                ly + s(2) + (cb_sz - r12_lh) / 2 + r12_asc,
                cx + cw - s(16),
                "Use Game Library settings for this game",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        if ly + s(24) > y && ly < y + h {
            hits.push(HitRect {
                x: cx + s(16),
                y: ly.max(y),
                w: cw - s(32),
                h: (ly + s(24)).min(y + h) - ly.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::SteamOptToggle,
            });
        }
        ly += s(24) + s(8);

        let kept = st
            .steam_records
            .iter()
            .any(|(k, r)| r.old.as_deref().is_some_and(|o| !o.is_empty()) && k.ends_with(&format!(":{}", g.appid)));
        let st_line = if library::has_wrapper(&g) {
            if kept {
                "Steam: set up ✓ · your own options kept"
            } else {
                "Steam: set up ✓"
            }
        } else if on && st.scan.steam.running {
            "Steam: set up as soon as Steam closes"
        } else if on {
            "Steam: being set up"
        } else if !g.launch_options.is_empty() {
            "Steam: not set up · its own options are used"
        } else {
            "Steam: not set up"
        };
        if ly >= clip.y0 && ly + r12_lh <= clip.y1 {
            surf.draw_text(text, cx + s(16), ly + r12_asc, cx + cw - s(16), st_line, 12.0, scale, FontRole::UiRegular, pal.text_dim);
        }
        ly += r12_lh + s(10);
    }

    // ▸ Advanced toggle
    let adv_lbl = if st.advanced_open { "▾ Advanced" } else { "▸ Advanced" };
    if ly >= clip.y0 && ly + s(22) <= clip.y1 {
        surf.draw_text(text, cx + s(16), ly + r12_asc, cx + s(140), adv_lbl, 12.0, scale, FontRole::UiRegular, pal.text);
    }
    if ly + s(24) > y && ly < y + h {
        hits.push(HitRect {
            x: cx + s(14),
            y: ly.max(y),
            w: s(110),
            h: (ly + s(24)).min(y + h) - ly.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::AdvToggle,
        });
    }
    ly += s(24);

    if st.advanced_open {
        ly += s(8);
        let prog_txt = if g.source == "steam" || g.source == "shortcut" {
            g.launch.get(1).cloned().unwrap_or_else(|| "steam".into())
        } else if !g.launcher.is_empty() {
            g.launcher.clone()
        } else {
            g.exe.clone()
        };
        if ly >= clip.y0 && ly + r12_lh <= clip.y1 {
            surf.draw_text(text, cx + s(16), ly + r12_asc, val_x - s(8), "Program", 12.0, scale, FontRole::UiRegular, pal.text);
            let el = text.elide_right(&prog_txt, val_w, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(text, val_x, ly + r12_asc, cx + cw - s(16), &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
        }
        ly += s(24) + s(8);

        if g.source == "steam" || g.source == "shortcut" {
            if ly >= clip.y0 && ly + row_h <= clip.y1 {
                surf.draw_text(
                    text,
                    cx + s(16),
                    ly + (row_h - r12_lh) / 2 + r12_asc,
                    val_x - s(8),
                    "Steam launch options",
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            draw_text_input(
                surf,
                text,
                val_x,
                ly,
                val_w,
                row_h,
                &g.launch_options,
                "none",
                false,
                false,
                pal,
                scale,
                clip,
            );
            ly += row_h + s(8);
        }
        if let Some(ref lo) = plan.launch_option {
            if ly >= clip.y0 && ly + row_h <= clip.y1 {
                surf.draw_text(
                    text,
                    cx + s(16),
                    ly + (row_h - r12_lh) / 2 + r12_asc,
                    val_x - s(8),
                    "With the Game Library",
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            let copy_w = s(78);
            let field_w = (val_w - copy_w - s(6)).max(s(80));
            draw_text_input(surf, text, val_x, ly, field_w, row_h, lo, "", false, false, pal, scale, clip);
            draw_icon_button(
                surf,
                text,
                val_x + field_w + s(6),
                ly,
                copy_w,
                row_h,
                UiIcon::Copy,
                "Copy",
                true,
                pal,
                scale,
                clip,
            );
            if ly + row_h > y && ly < y + h {
                hits.push(HitRect {
                    x: val_x + field_w + s(6),
                    y: ly.max(y),
                    w: copy_w,
                    h: (ly + row_h).min(y + h) - ly.max(y),
                    cursor: CursorKind::Pointer,
                    action: HitAction::CopyWrapBtn,
                });
            }
            ly += row_h + s(6);
            let note_lines = wrap_lines(
                text,
                "Steam starts its games itself: this line in a game's Steam launch options lets the Game Library's settings reach it.",
                cw - s(32),
                11.0,
                scale,
                FontRole::UiRegular,
                2,
            );
            let (sasc, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
            for ln in &note_lines {
                if ly >= clip.y0 && ly + slh <= clip.y1 {
                    surf.draw_text(text, cx + s(16), ly + sasc, cx + cw - s(16), ln, 11.0, scale, FontRole::UiRegular, pal.text_dim);
                }
                ly += slh + s(2);
            }
            ly += s(8);
        }

        // Extra environment editable field
        if ly >= clip.y0 && ly + row_h <= clip.y1 {
            surf.draw_text(
                text,
                cx + s(16),
                ly + (row_h - r12_lh) / 2 + r12_asc,
                val_x - s(8),
                "Extra environment",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        draw_text_input(
            surf,
            text,
            val_x,
            ly,
            val_w,
            row_h,
            &st.env_edit_text,
            "NAME=value NAME2=value",
            st.focus == FocusField::Env,
            false,
            pal,
            scale,
            clip,
        );
        if ly + row_h > y && ly < y + h {
            hits.push(HitRect {
                x: val_x,
                y: ly.max(y),
                w: val_w,
                h: (ly + row_h).min(y + h) - ly.max(y),
                cursor: CursorKind::Text,
                action: HitAction::EnvField,
            });
        }
    }
    py += launch_card_h + s(14);

    // 8. Card 3 — PROTON AND PREFIX
    let is32 = g.arch.as_deref() == Some("32-bit");
    let has_fixes = !g.fixes.is_empty() || g.sandboxed;
    let pfx_card_h = s(14)
        + h12_lh
        + s(12)
        + s(24)
        + s(24)
        + if has_fixes { s(24) } else { 0 }
        + s(36)
        + if is32 { s(48) } else { 0 }
        + s(16);
    draw_esports_card(surf, cx, py, cw, pfx_card_h, scale, pal, true, clip);

    let mut ry = py + s(14);
    draw_section_heading(surf, text, cx + s(16), ry, UiIcon::Wrench, "PROTON AND PREFIX", pal, scale, clip);
    ry += h12_lh + s(12);

    let tool_disp = {
        let base = if !g.tool.is_empty() {
            g.tool.clone()
        } else if g.tool_why == "native" {
            "Native (Linux)".into()
        } else {
            "Not known yet".into()
        };
        if !g.tool_why.is_empty() && g.tool_why != "native" {
            format!("{base} · {}", g.tool_why)
        } else {
            base
        }
    };
    if ry >= clip.y0 && ry + r12_lh <= clip.y1 {
        surf.draw_text(text, cx + s(16), ry + r12_asc, cx + s(86), "Proton", 12.0, scale, FontRole::UiRegular, pal.text);
        let el = text.elide_right(&tool_disp, cw - s(106), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, cx + s(86), ry + r12_asc, cx + cw - s(16), &el, 12.0, scale, FontRole::UiRegular, pal.text);
    }
    ry += s(24);

    let pfx_disp = if g.prefix.is_empty() { "None" } else { g.prefix.as_str() };
    if ry >= clip.y0 && ry + r12_lh <= clip.y1 {
        surf.draw_text(text, cx + s(16), ry + r12_asc, cx + s(86), "Prefix", 12.0, scale, FontRole::UiRegular, pal.text);
        let el = text.elide_right(pfx_disp, cw - s(106), 11.5, scale, FontRole::UiRegular);
        surf.draw_text(text, cx + s(86), ry + r12_asc, cx + cw - s(16), &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
    }
    ry += s(24);

    if has_fixes {
        let mut ftxt = g.fixes.join(", ");
        if g.sandboxed {
            if !ftxt.is_empty() {
                ftxt.push_str(" · ");
            }
            ftxt.push_str("runs in a sandbox (bwrap)");
        }
        if ry >= clip.y0 && ry + r12_lh <= clip.y1 {
            surf.draw_text(text, cx + s(16), ry + r12_asc, cx + s(86), "Fixes", 12.0, scale, FontRole::UiRegular, pal.text);
            let el = text.elide_right(&ftxt, cw - s(106), 11.5, scale, FontRole::UiRegular);
            surf.draw_text(text, cx + s(86), ry + r12_asc, cx + cw - s(16), &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
        }
        ry += s(24);
    }

    // 4 Tool buttons: Game folder | Open prefix | Wine settings | Logs
    let tool_specs = [
        ("folder", "Game folder", UiIcon::Folder, !g.folder.is_empty() && g.available),
        ("prefix", "Open prefix", UiIcon::Folder, !g.prefix.is_empty()),
        ("winecfg", "Wine settings", UiIcon::Wrench, !g.prefix.is_empty() && !g.compat.is_empty()),
        ("logs", "Logs", UiIcon::Document, true),
    ];
    let mut bx = cx + s(16);
    let tb_h = s(28);
    for (tkey, tlbl, tic, enabled) in tool_specs {
        let bw = text.measure_width(tlbl, 11.5, scale, FontRole::UiRegular) + s(34);
        draw_icon_button(surf, text, bx, ry, bw, tb_h, tic, tlbl, enabled, pal, scale, clip);
        if enabled && ry + tb_h > y && ry < y + h {
            hits.push(HitRect {
                x: bx,
                y: ry.max(y),
                w: bw,
                h: (ry + tb_h).min(y + h) - ry.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::ToolBtn(tkey.to_string()),
            });
        }
        bx += bw + s(6);
    }
    ry += tb_h + s(10);

    if is32 {
        let checked = plan.wow64_set || prof.wow64 == "on";
        draw_checkbox(surf, cx + s(16), ry, cb_sz, checked, pal, scale, clip);
        if ry >= clip.y0 && ry + s(22) <= clip.y1 {
            surf.draw_text(
                text,
                cx + s(16) + cb_sz + s(6),
                ry + (cb_sz - r12_lh) / 2 + r12_asc,
                cx + cw - s(16),
                "Run in 64-bit mode (so the overlay works)",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        if ry + s(22) > y && ry < y + h {
            hits.push(HitRect {
                x: cx + s(16),
                y: ry.max(y),
                w: cw - s(32),
                h: (ry + s(22)).min(y + h) - ry.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::Wow64Toggle,
            });
        }
        ry += s(22);
        let wn = if plan.wow64_set {
            "32-bit game: runs in 64-bit mode so the overlay works.".into()
        } else {
            format!("32-bit game: {}.", if plan.wow64_why.is_empty() { "runs as it is" } else { &plan.wow64_why })
        };
        let (sasc, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        if ry >= clip.y0 && ry + slh <= clip.y1 {
            surf.draw_text(text, cx + s(16), ry + sasc, cx + cw - s(16), &wn, 11.0, scale, FontRole::UiRegular, pal.text_dim);
        }
    }
    py += pfx_card_h + s(14);

    // 9. Bottom row: Choose cover... | Hide from the library | Uninstall...
    let mut btx = cx;
    let bh = s(30);
    let cov_w = text.measure_width("Choose cover...", 12.0, scale, FontRole::UiRegular) + s(24);
    draw_push_button(surf, text, btx, py, cov_w, bh, "Choose cover...", false, false, true, pal, scale, clip);
    if py + bh > y && py < y + h {
        hits.push(HitRect {
            x: btx,
            y: py.max(y),
            w: cov_w,
            h: (py + bh).min(y + h) - py.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::ChooseCoverBtn,
        });
    }
    btx += cov_w + s(8);

    let hide_w = text.measure_width("Hide from the library", 12.0, scale, FontRole::UiRegular) + s(24);
    draw_push_button(surf, text, btx, py, hide_w, bh, "Hide from the library", false, prof.hidden, true, pal, scale, clip);
    if py + bh > y && py < y + h {
        hits.push(HitRect {
            x: btx,
            y: py.max(y),
            w: hide_w,
            h: (py + bh).min(y + h) - py.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::HideToggle,
        });
    }
    btx += hide_w + s(8);

    if (g.source == "steam" && g.installed && g.available) || g.source == "local" {
        let un_w = text.measure_width("Uninstall...", 12.0, scale, FontRole::UiRegular) + s(24);
        draw_push_button(surf, text, btx, py, un_w, bh, "Uninstall...", false, false, true, pal, scale, clip);
        if py + bh > y && py < y + h {
            hits.push(HitRect {
                x: btx,
                y: py.max(y),
                w: un_w,
                h: (py + bh).min(y + h) - py.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::UninstallBtn,
            });
        }
    }
    py += bh + pad;

    let total_panel_h = (py - start_y) + pad;
    st.panel_max_scroll = (total_panel_h - h).max(0);
    st.panel_scroll = st.panel_scroll.clamp(0, st.panel_max_scroll);

    draw_scrollbar(
        surf,
        x + w - sb_w,
        y,
        sb_w,
        h,
        st.panel_scroll,
        st.panel_max_scroll,
        total_panel_h,
        pal,
        scale,
        hits,
        false,
    );
}

// ---------------------------------------------------------------------------
// Reusable Widget Painters (1:1 Esports look)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_section_heading(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    icon: UiIcon,
    title: &str,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let ic = s(18);
    draw_ui_icon(surf, icon, x, y, ic, pal.gold, scale, clip);
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let base = y + (ic - lh) / 2 + asc;
    if base - asc >= clip.y0 && base <= clip.y1 {
        draw_spaced_text(
            surf,
            text,
            x + ic + s(8),
            base,
            clip.x1 - s(8),
            title,
            12.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_icon_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    icon: UiIcon,
    label: &str,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    let border = if enabled { pal.card_border } else { pal.line };
    let fg = if enabled { pal.text } else { pal.text_faint };
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, pal.card);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, border);
    }
    let ic = s(14);
    let (asc, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let tw = text.measure_width(label, 11.5, scale, FontRole::UiRegular);
    let total = ic + s(5) + tw;
    let sx = x + (w - total) / 2;
    draw_ui_icon(surf, icon, sx, y + (h - ic) / 2, ic, fg, scale, cl);
    let base = y + (h - lh) / 2 + asc;
    if base - asc >= cl.y0 && base <= cl.y1 {
        surf.draw_text(text, sx + ic + s(5), base, x + w - 4, label, 11.5, scale, FontRole::UiRegular, fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_push_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    primary: bool,
    checked: bool,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = (1.0 * scale).round().max(1.0) as i32;
    let (bg, border, fg, role) = if primary && enabled {
        (pal.play_top, pal.play_bottom, pal.gold_text, FontRole::UiBold)
    } else if !enabled {
        (pal.card, pal.line, pal.text_faint, FontRole::UiRegular)
    } else if checked {
        (pal.card_top, pal.accent, pal.text, FontRole::UiBold)
    } else {
        (pal.card, pal.card_border, pal.text, FontRole::UiRegular)
    };
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, bg);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, border);
    }
    let (asc, _, lh) = text.line_metrics(12.0, scale, role);
    let tw = text.measure_width(label, 12.0, scale, role);
    let base = y + (h - lh) / 2 + asc;
    if base - asc >= cl.y0 && base <= cl.y1 {
        surf.draw_text(
            text,
            x + (w - tw) / 2,
            base,
            x + w - 4,
            label,
            12.0,
            scale,
            role,
            fg,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_combo_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, pal.field);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, pal.field_border);
    }
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base = y + (h - lh) / 2 + asc;
    if base - asc >= cl.y0 && base <= cl.y1 {
        let el = text.elide_right(label, (w - s(26)).max(12), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + s(8),
            base,
            x + w - s(18),
            &el,
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled { pal.field_text } else { pal.text_faint },
        );
    }
    draw_caret_tri(
        surf,
        x + w - s(10),
        y + h / 2,
        s(3),
        false,
        if enabled { pal.text_dim } else { pal.text_faint },
        cl,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_spinbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    btn_w: i32,
    label: &str,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, pal.field);
    let bx = x + w - btn_w;
    if bx < cl.x1 && x + w > cl.x0 {
        surf.fill_rect(bx.max(cl.x0), y0, (x + w).min(cl.x1) - bx.max(cl.x0), y1 - y0, pal.card);
    }
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, pal.field_border);
        surf.fill_rect(bx, y, b, h, pal.field_border);
        surf.fill_rect(bx, y + h / 2, btn_w, b, pal.field_border);
    }
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base = y + (h - lh) / 2 + asc;
    if base - asc >= cl.y0 && base <= cl.y1 {
        surf.draw_text(
            text,
            x + s(8),
            base,
            bx - s(4),
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.field_text,
        );
    }
    draw_caret_tri(surf, bx + btn_w / 2, y + h / 4, s(4), true, pal.text_dim, cl);
    draw_caret_tri(surf, bx + btn_w / 2, y + (h * 3) / 4, s(4), false, pal.text_dim, cl);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    value: &str,
    placeholder: &str,
    focused: bool,
    with_search_icon: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, pal.field);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(
            x,
            y,
            w,
            h,
            b,
            if focused { pal.field_border_focus } else { pal.field_border },
        );
    }
    let mut tx = x + s(8);
    if with_search_icon {
        let ic = s(16);
        draw_ui_icon(surf, UiIcon::Search, tx, y + (h - ic) / 2, ic, pal.text_dim, scale, cl);
        tx += ic + s(6);
    }
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base = y + (h - lh) / 2 + asc;
    let max_x = x + w - if with_search_icon && !value.is_empty() { s(26) } else { s(8) };
    if base - asc >= cl.y0 && base <= cl.y1 {
        if value.is_empty() {
            surf.draw_text(text, tx, base, max_x, placeholder, 12.0, scale, FontRole::UiRegular, pal.text_dim);
        } else {
            let el = text.elide_right(value, (max_x - tx).max(16), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(text, tx, base, max_x, &el, 12.0, scale, FontRole::UiRegular, pal.field_text);
        }
        if focused {
            let cw = text.measure_width(value, 12.0, scale, FontRole::UiRegular);
            let caret_x = (tx + cw + s(1)).min(max_x);
            surf.fill_rect(caret_x, y + s(6), s(1).max(1), h - s(12), pal.field_text);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented<F>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    widths: &[i32],
    h: i32,
    items: &[(&str, &str)],
    current: &str,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
    mut on_rect: F,
) where
    F: FnMut(&str, i32, i32, i32, i32),
{
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let total_w: i32 = widths.iter().sum();
    let outer_cut = s(7).max(2);
    let inner_cut = s(5).max(2);
    let b = s(1).max(1);

    fill_chamfer_rect(surf, x, y, total_w, h, outer_cut, ChamferCorners::TL_BR, pal.seg, clip);
    stroke_chamfer_rect(surf, x, y, total_w, h, outer_cut, ChamferCorners::TL_BR, b, pal.field_border, 255, clip);

    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let mut sx = x;
    for (idx, (&(val, lbl), &sw)) in items.iter().zip(widths.iter()).enumerate() {
        let on = val == current;
        if on {
            let corners = ChamferCorners {
                tl: idx == 0,
                tr: false,
                br: idx + 1 == items.len(),
                bl: false,
            };
            let pad = s(2);
            fill_chamfer_rect(
                surf,
                sx + pad,
                y + pad,
                sw - pad * 2,
                h - pad * 2,
                inner_cut,
                corners,
                if enabled { pal.accent_text_bg } else { pal.line },
                clip,
            );
        }
        let fg = if on {
            if enabled { pal.seg_on_text } else { pal.text_faint }
        } else if enabled {
            pal.text_dim
        } else {
            pal.text_faint
        };
        let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiBold);
        let base = y + (h - lh) / 2 + asc;
        if base - asc >= clip.y0 && base <= clip.y1 {
            surf.draw_text(
                text,
                sx + (sw - tw) / 2,
                base,
                sx + sw - 2,
                lbl,
                12.0,
                scale,
                FontRole::UiBold,
                fg,
            );
        }
        on_rect(val, sx, y, sw, h);
        sx += sw;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll: i32,
    max_scroll: i32,
    content_h: i32,
    pal: &EsportsPalette,
    scale: f32,
    hits: &mut Vec<HitRect>,
    is_grid: bool,
) {
    if max_scroll <= 0 || content_h <= h {
        return;
    }
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let min_hit_w = (14.0 * scale).round() as i32;
    let Some(sb) = VScrollbar::compute(x, y, w, h, h, content_h, scroll, s(32), min_hit_w) else {
        return;
    };
    let track = if pal.dark { pal.nav } else { pal.line };
    let thumb_col = if pal.dark { (0x4b, 0x55, 0x63) } else { (0x9c, 0xa3, 0xaf) };
    surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, track);
    let pad = s(2);
    surf.fill_rect(
        sb.track_x + pad,
        sb.thumb_y + pad,
        (sb.track_w - pad * 2).max(2),
        (sb.thumb_h - pad * 2).max(8),
        thumb_col,
    );
    hits.push(HitRect {
        x: sb.hit_x,
        y: sb.track_y,
        w: sb.hit_w,
        h: sb.track_h,
        cursor: CursorKind::Pointer,
        action: if is_grid {
            HitAction::GridScrollbar(sb)
        } else {
            HitAction::PanelScrollbar(sb)
        },
    });
}

// ---------------------------------------------------------------------------
// Native Settings Modal Dialog (matches `installer.py::SettingsDialog`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_settings_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: u32,
    text: &mut TextEngine,
    st: &mut AppState,
    scale: f32,
    repaint_host: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let dw = s(560) as u32;
    let dh = s(320) as u32;
    let screen = &conn.setup().roots[screen_num];
    let dx = (screen.width_in_pixels as i32 - dw as i32) / 2;
    let dy = (screen.height_in_pixels as i32 - dh as i32) / 2;
    let (dx, dy, dw, dh) = window_geom::clamp_client_to_workarea(
        conn, screen_num, dx, dy, dw, dh, dw, dh,
    );

    let Ok(win_h) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        dx,
        dy,
        dw,
        dh,
        dw,
        dh,
        Some((dw, dh)),
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win_h.window, "Game Library settings");
    window_geom::set_wm_class(conn, win_h.window, APP, APP);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dw, dh);
    let mut note = String::new();

    let render_dlg = |surf: &mut ShmSurface, text: &mut TextEngine, st: &AppState, note: &str| {
        let pal = st.palette();
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let clip = ClipRect::full(surf);
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, s(1).max(1), pal.card_border);

        let (ha, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (ra, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let mut y = s(18);
        draw_spaced_text(surf, text, s(20), y + ha, w - s(20), "SETTINGS", 15.0, scale, FontRole::UiBold, s(2), pal.text);
        y += hlh + s(16);

        let cb = s(16);
        // 1. Ask for password
        draw_checkbox(surf, s(20), y, cb, st.settings.ask_password, &pal, scale, clip);
        surf.draw_text(text, s(20) + cb + s(8), y + (cb - rlh) / 2 + ra, w - s(20), "Ask for my password before installing or running programs", 12.0, scale, FontRole::UiRegular, pal.text);
        y += s(34);

        // 2. Ask before starting a game
        draw_checkbox(surf, s(20), y, cb, st.settings.confirm_play, &pal, scale, clip);
        surf.draw_text(text, s(20) + cb + s(8), y + (cb - rlh) / 2 + ra, w - s(20), "Ask before starting a game", 12.0, scale, FontRole::UiRegular, pal.text);
        y += s(34);

        // 3. Also pick not-installed games (R22)
        draw_checkbox(surf, s(20), y, cb, st.settings.pick_not_installed, &pal, scale, clip);
        surf.draw_text(text, s(20) + cb + s(8), y + (cb - rlh) / 2 + ra, w - s(20), "What to play?: also pick games that are not installed", 12.0, scale, FontRole::UiRegular, pal.text);
        y += s(34);

        // 4. Forget snoozed picks button
        let fb_w = s(220);
        let bh = s(30);
        draw_push_button(surf, text, s(20), y, fb_w, bh, "Forget snoozed picks", false, false, true, &pal, scale, clip);
        y += bh + s(14);

        if !note.is_empty() {
            surf.draw_text(text, s(20), y + ra, w - s(20), note, 12.0, scale, FontRole::UiRegular, pal.note);
        }

        // Close button
        let cl_w = s(96);
        draw_push_button(surf, text, w - s(20) - cl_w, h - s(18) - bh, cl_w, bh, "Close", true, false, true, &pal, scale, clip);
    };

    render_dlg(&mut surf, text, st, &note);
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let mut open = true;
    while open && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;
        while let Some(ev) = stash.take().or_else(|| next_x_event(conn)) {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win_h.window {
                        dirty = true;
                    } else if ex.window == parent {
                        repaint_host();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win_h.window && cm.data.as_data32()[0] == win_h.wm_delete_window {
                        open = false;
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                        open = false;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let w = surf.width() as i32;
                    let h = surf.height() as i32;
                    let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
                    let y0 = s(18) + hlh + s(16);
                    let bh = s(30);
                    let cl_w = s(96);
                    if py >= y0 - s(4) && py < y0 + s(24) {
                        let next = !st.settings.ask_password;
                        let _ = st.settings.save_key("ask_password", json!(next));
                        dirty = true;
                    } else if py >= y0 + s(30) && py < y0 + s(58) {
                        let next = !st.settings.confirm_play;
                        let _ = st.settings.save_key("confirm_play", json!(next));
                        dirty = true;
                    } else if py >= y0 + s(64) && py < y0 + s(92) {
                        let next = !st.settings.pick_not_installed;
                        let _ = st.settings.save_key("pick_not_installed", json!(next));
                        dirty = true;
                    } else if px >= s(20) && px < s(240) && py >= y0 + s(100) && py < y0 + s(100) + bh {
                        store::forget_snoozed();
                        note = "Snoozed picks cleared.".into();
                        dirty = true;
                    } else if px >= w - s(20) - cl_w && px < w - s(20) && py >= h - s(18) - bh && py < h - s(18) {
                        open = false;
                    }
                }
                _ => {}
            }
        }
        if dirty && open {
            render_dlg(&mut surf, text, st, &note);
            let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }
        stash = wait_x_or_signal(conn, xfd);
    }
    surf.release(conn);
    let _ = conn.unmap_window(win_h.window);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.sync();
    repaint_host();
}

fn pick_via_filedialog(folder_mode: bool, title: &str, filter: Option<&str>) -> Option<PathBuf> {
    let exe = setup::find_exe("nfua-filedialog")
        .or_else(|| setup::find_exe("nfua-filedialog-rs"))?;
    let mut cmd = Command::new(exe);
    if folder_mode {
        cmd.arg("--folder");
    } else {
        cmd.arg("--open");
    }
    cmd.args(["--title", title]);
    if let Some(f) = filter {
        cmd.args(["--filter", f]);
    }
    let out = cmd.stdin(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if line.is_empty() {
        None
    } else {
        Some(PathBuf::from(line))
    }
}

/// Native C6 **Add Game / Installer Wizard** modal (PE32/PE64/MSI/ELF inspector + bwrap sandbox).
#[allow(clippy::too_many_arguments)]
fn show_installer_wizard_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: u32,
    text: &mut TextEngine,
    st: &mut AppState,
    initial_path: Option<PathBuf>,
    initial_mode: Option<&str>,
    scale: f32,
    repaint_host: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let dw = s(640) as u32;
    let dh = s(460) as u32;
    let screen = &conn.setup().roots[screen_num];
    let dx = (screen.width_in_pixels as i32 - dw as i32) / 2;
    let dy = (screen.height_in_pixels as i32 - dh as i32) / 2;
    let (dx, dy, dw, dh) = window_geom::clamp_client_to_workarea(
        conn, screen_num, dx, dy, dw, dh, dw, dh,
    );

    let Ok(win_h) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        dx,
        dy,
        dw,
        dh,
        dw,
        dh,
        Some((dw, dh)),
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win_h.window, "Add Game / Installer Wizard");
    window_geom::set_wm_class(conn, win_h.window, APP, APP);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dw, dh);

    let mut path_str = initial_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut facts: Option<pe::InspectResult> = if !path_str.is_empty() {
        Some(pe::inspect(std::path::Path::new(&path_str)))
    } else {
        None
    };
    let mut game_name = facts
        .as_ref()
        .map(|f| f.suggested_name.clone())
        .unwrap_or_default();
    let mut mode = initial_mode
        .map(String::from)
        .or_else(|| {
            facts
                .as_ref()
                .map(|f| if f.is_setup { "install".into() } else { "add".into() })
        })
        .unwrap_or_else(|| "install".into());
    let mut sandbox_on = setup::find_exe("bwrap").is_some();
    let mut network_on = false;
    let mut focus_idx: usize = 0; // 0 = path, 1 = name
    let mut status_msg = String::new();
    let mut status_err = false;
    let tools = setup::discover_tools();
    let mut tool_idx: usize = 0;

    // Set once the user types into the name field: from then on a path change keeps their name.
    let mut name_user_set = false;
    let refresh_inspect = |p: &str,
                           facts: &mut Option<pe::InspectResult>,
                           name: &mut String,
                           mode: &mut String,
                           user_named: bool| {
        if p.trim().is_empty() {
            *facts = None;
            if !user_named {
                name.clear();
            }
            return;
        }
        let res = pe::inspect(std::path::Path::new(p.trim()));
        *name = wizard_name_after_path(name, &res.suggested_name, user_named);
        if res.error.is_empty() {
            *mode = if res.is_setup {
                "install".into()
            } else {
                "add".into()
            };
        }
        *facts = Some(res);
    };

    let render_dlg = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      pal: &EsportsPalette,
                      path_str: &str,
                      game_name: &str,
                      facts: Option<&pe::InspectResult>,
                      mode: &str,
                      sandbox_on: bool,
                      network_on: bool,
                      tool_label: &str,
                      focus_idx: usize,
                      status_msg: &str,
                      status_err: bool| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let clip = ClipRect::full(surf);
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, s(1).max(1), pal.card_border);

        let (ha, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (ra, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let pad = s(20);
        let mut y = s(18);
        draw_spaced_text(
            surf,
            text,
            pad,
            y + ha,
            w - pad,
            "ADD GAME / INSTALLER WIZARD",
            15.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        y += hlh + s(14);

        // 1. Setup file / executable path + Browse
        surf.draw_text(text, pad, y + ra, w - pad, "Setup file or game program (.exe, .msi, or Linux binary)", 12.0, scale, FontRole::UiRegular, pal.note);
        y += rlh + s(6);
        let browse_w = s(96);
        let fld_h = s(30);
        let fld_w = w - pad * 2 - browse_w - s(8);
        draw_text_input(
            surf,
            text,
            pad,
            y,
            fld_w,
            fld_h,
            path_str,
            "/path/to/setup.exe or game binary...",
            focus_idx == 0,
            false,
            pal,
            scale,
            clip,
        );
        draw_push_button(
            surf,
            text,
            pad + fld_w + s(8),
            y,
            browse_w,
            fld_h,
            "Browse...",
            false,
            false,
            true,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(10);

        // Live PE/MSI/ELF inspection strip
        let insp_h = s(44);
        surf.fill_rect(pad, y, w - pad * 2, insp_h, pal.card);
        surf.stroke_rect(pad, y, w - pad * 2, insp_h, s(1).max(1), pal.card_border);
        let summary = match facts {
            Some(f) if !f.error.is_empty() => format!("Inspect: {}", f.error),
            Some(f) => {
                let arch = f.arch.as_deref().unwrap_or("unknown arch");
                let sub = match f.gui {
                    Some(true) => "GUI",
                    Some(false) => "Console",
                    None => "Native",
                };
                let eng = f
                    .engine
                    .as_deref()
                    .map(|e| format!(" · Engine: {e}"))
                    .unwrap_or_default();
                let co = f
                    .info
                    .get("CompanyName")
                    .map(|c| format!(" · {c}"))
                    .unwrap_or_default();
                format!("{} · {arch} {sub}{eng}{co}", f.kind_label)
            }
            None => "Pick or enter a file to inspect PE32/PE64/MSI headers & installer hints.".into(),
        };
        let summary_el = text.elide_right(&summary, w - pad * 2 - s(20), 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad + s(10),
            y + (insp_h - rlh) / 2 + ra,
            w - pad - s(10),
            &summary_el,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += insp_h + s(12);

        // 2. Game Name
        surf.draw_text(text, pad, y + ra, w - pad, "Game name (creates ~/Games/<Name>)", 12.0, scale, FontRole::UiRegular, pal.note);
        y += rlh + s(6);
        draw_text_input(
            surf,
            text,
            pad,
            y,
            w - pad * 2,
            fld_h,
            game_name,
            "Game title...",
            focus_idx == 1,
            false,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(14);

        // 3. Mode segmented selector
        let seg_w = [s(120), s(140), s(120)];
        draw_segmented(
            surf,
            text,
            pad,
            y,
            &seg_w,
            s(28),
            &[
                ("install", "Install setup"),
                ("add", "Add unpacked"),
                ("run-once", "Run once"),
            ],
            mode,
            true,
            pal,
            scale,
            clip,
            |_, _, _, _, _| {},
        );
        let tool_el = text.elide_right(tool_label, w - pad - (pad + s(396)), 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            surf_text_bypass(text),
            pad + s(396),
            y + (s(28) - rlh) / 2 + ra,
            w - pad,
            &tool_el,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.note,
        );
        y += s(40);

        // 4. bwrap Sandbox + Network checkboxes
        let cb = s(16);
        draw_checkbox(surf, pad, y, cb, sandbox_on, pal, scale, clip);
        surf.draw_text(
            text,
            pad + cb + s(8),
            y + (cb - rlh) / 2 + ra,
            w - pad,
            "Run inside bwrap sandbox (isolated $HOME, PID/IPC, read-only system)",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += s(28);
        draw_checkbox(surf, pad, y, cb, network_on, pal, scale, clip);
        surf.draw_text(
            text,
            pad + cb + s(8),
            y + (cb - rlh) / 2 + ra,
            w - pad,
            "Allow network access inside sandbox",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += s(30);

        if !status_msg.is_empty() {
            let st_el = text.elide_right(status_msg, w - pad * 2, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad,
                y + ra,
                w - pad,
                &st_el,
                11.5,
                scale,
                FontRole::UiRegular,
                if status_err { pal.danger } else { pal.accent },
            );
        }

        // Bottom buttons: Install / Add Game + Cancel
        let bh = s(32);
        let cancel_w = s(96);
        let go_w = s(150);
        let by = h - s(18) - bh;
        let primary_lbl = match mode {
            "install" => "Install Game",
            "add" => "Add Game",
            _ => "Run Once",
        };
        draw_push_button(
            surf,
            text,
            w - pad - cancel_w,
            by,
            cancel_w,
            bh,
            "Cancel",
            false,
            false,
            true,
            pal,
            scale,
            clip,
        );
        draw_push_button(
            surf,
            text,
            w - pad - cancel_w - s(10) - go_w,
            by,
            go_w,
            bh,
            primary_lbl,
            true,
            false,
            !path_str.trim().is_empty(),
            pal,
            scale,
            clip,
        );
    };

    let tool_label = |idx: usize| -> String {
        tools
            .get(idx)
            .map(|t| format!("Tool: {}", t.name))
            .unwrap_or_else(|| "Tool: Native / Auto".into())
    };

    let pal = st.palette();
    render_dlg(
        &mut surf,
        text,
        &pal,
        &path_str,
        &game_name,
        facts.as_ref(),
        &mode,
        sandbox_on,
        network_on,
        &tool_label(tool_idx),
        focus_idx,
        &status_msg,
        status_err,
    );
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let mut open = true;
    while open && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;
        while let Some(ev) = stash.take().or_else(|| next_x_event(conn)) {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win_h.window {
                        dirty = true;
                    } else if ex.window == parent {
                        repaint_host();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win_h.window && cm.data.as_data32()[0] == win_h.wm_delete_window {
                        open = false;
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods: u16 = kp.state.into();
                    let ctrl = mods & u16::from(KeyButMask::CONTROL) != 0;
                    let typed: Option<String> = if ctrl && (sym == b'v' as u32 || sym == b'V' as u32) {
                        paste_from_clipboard(conn, win_h.window)
                    } else {
                        typed_char(conn, kp.detail, mods).map(String::from)
                    };
                    if sym == XK_ESCAPE {
                        open = false;
                    } else if sym == XK_TAB {
                        focus_idx = (focus_idx + 1) % 2;
                        dirty = true;
                    } else if sym == XK_BACKSPACE {
                        if focus_idx == 0 {
                            path_str.pop();
                            refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                        } else {
                            game_name.pop();
                            name_user_set = !game_name.is_empty();
                        }
                        dirty = true;
                    } else if let Some(t) = typed {
                        if focus_idx == 0 {
                            path_str.push_str(&t);
                            refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                        } else {
                            game_name.push_str(&t);
                            name_user_set = true;
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let w = surf.width() as i32;
                    let h = surf.height() as i32;
                    let pad = s(20);
                    let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
                    let (_, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                    let fld_h = s(30);
                    let browse_w = s(96);
                    let fld_w = w - pad * 2 - browse_w - s(8);

                    let y_path = s(18) + hlh + s(14) + rlh + s(6);
                    let y_name = y_path + fld_h + s(10) + s(44) + s(12) + rlh + s(6);
                    let y_mode = y_name + fld_h + s(14);
                    let y_sb = y_mode + s(40);
                    let y_net = y_sb + s(28);
                    let bh = s(32);
                    let by = h - s(18) - bh;
                    let cancel_w = s(96);
                    let go_w = s(150);

                    if py >= y_path && py < y_path + fld_h {
                        if px >= pad + fld_w + s(8) && px < w - pad {
                            if let Some(picked) = pick_via_filedialog(
                                false,
                                "Select Setup File or Game Program",
                                Some("Programs & Setups|*.exe;*.msi;*.sh;*.AppImage"),
                            ) {
                                path_str = picked.to_string_lossy().into_owned();
                                refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                            }
                            dirty = true;
                        } else {
                            focus_idx = 0;
                            dirty = true;
                        }
                    } else if py >= y_name && py < y_name + fld_h {
                        focus_idx = 1;
                        dirty = true;
                    } else if py >= y_mode && py < y_mode + s(28) {
                        if px >= pad && px < pad + s(120) {
                            mode = "install".into();
                        } else if px >= pad + s(120) && px < pad + s(260) {
                            mode = "add".into();
                        } else if px >= pad + s(260) && px < pad + s(380) {
                            mode = "run-once".into();
                        } else if px >= pad + s(390) && !tools.is_empty() {
                            tool_idx = (tool_idx + 1) % tools.len();
                        }
                        dirty = true;
                    } else if py >= y_sb - s(4) && py < y_sb + s(22) {
                        sandbox_on = !sandbox_on;
                        dirty = true;
                    } else if py >= y_net - s(4) && py < y_net + s(22) {
                        network_on = !network_on;
                        dirty = true;
                    } else if py >= by && py < by + bh {
                        if px >= w - pad - cancel_w && px < w - pad {
                            open = false;
                        } else if px >= w - pad - cancel_w - s(10) - go_w
                            && px < w - pad - cancel_w - s(10)
                            && !path_str.trim().is_empty()
                        {
                            let req = setup::SetupRequest {
                                path: PathBuf::from(path_str.trim()),
                                mode: Some(mode.clone()),
                                name: Some(game_name.trim().to_string()).filter(|n| !n.is_empty()),
                                tool: tools.get(tool_idx).map(|t| t.name.clone()),
                                sandbox: Some(sandbox_on),
                                network: network_on,
                                ..Default::default()
                            };
                            match setup::run_setup(&req) {
                                Ok(_) => {
                                    st.reload_library();
                                    st.say_toast(
                                        format!("Game '{}' added to library.", game_name.trim()),
                                        4000,
                                        false,
                                    );
                                    open = false;
                                }
                                Err(e) => {
                                    status_msg = e;
                                    status_err = true;
                                    dirty = true;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if dirty && open {
            render_dlg(
                &mut surf,
                text,
                &pal,
                &path_str,
                &game_name,
                facts.as_ref(),
                &mode,
                sandbox_on,
                network_on,
                &tool_label(tool_idx),
                focus_idx,
                &status_msg,
                status_err,
            );
            let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }
        stash = wait_x_or_signal(conn, xfd);
    }
    surf.release(conn);
    let _ = conn.unmap_window(win_h.window);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.sync();
    repaint_host();
}

fn surf_text_bypass(t: &mut TextEngine) -> &mut TextEngine {
    t
}

/// Native C6 **Connect Steam Library** modal (SteamID64 / Vanity URL + masked Web API key).
#[allow(clippy::too_many_arguments)]
fn show_connect_steam_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: u32,
    text: &mut TextEngine,
    st: &mut AppState,
    scale: f32,
    repaint_host: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let dw = s(580) as u32;
    let dh = s(360) as u32;
    let screen = &conn.setup().roots[screen_num];
    let dx = (screen.width_in_pixels as i32 - dw as i32) / 2;
    let dy = (screen.height_in_pixels as i32 - dh as i32) / 2;
    let (dx, dy, dw, dh) = window_geom::clamp_client_to_workarea(
        conn, screen_num, dx, dy, dw, dh, dw, dh,
    );

    let Ok(win_h) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        dx,
        dy,
        dw,
        dh,
        dw,
        dh,
        Some((dw, dh)),
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win_h.window, "Connect Steam Library");
    window_geom::set_wm_class(conn, win_h.window, APP, APP);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dw, dh);

    let mut account_str = webapi::saved_account()
        .or_else(|| webapi::detect_steamid64(None))
        .unwrap_or_default();
    let mut api_key_str = String::new();
    let mut focus_idx: usize = if account_str.is_empty() { 0 } else { 1 };
    let mut has_saved_key = webapi::has_key();
    let mut status_msg = if has_saved_key {
        "A Steam Web API key is already stored securely in your keyring.".to_string()
    } else {
        format!("Get your key at {}", webapi::KEY_PAGE)
    };
    let mut status_err = false;
    let pal = st.palette();

    let render_dlg = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      pal: &EsportsPalette,
                      account_str: &str,
                      api_key_str: &str,
                      has_saved_key: bool,
                      focus_idx: usize,
                      status_msg: &str,
                      status_err: bool| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let clip = ClipRect::full(surf);
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, s(1).max(1), pal.card_border);

        let (ha, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (ra, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let pad = s(20);
        let fld_h = s(30);
        let mut y = s(18);
        draw_spaced_text(
            surf,
            text,
            pad,
            y + ha,
            w - pad,
            "CONNECT STEAM LIBRARY",
            15.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        y += hlh + s(10);
        surf.draw_text(
            text,
            pad,
            y + ra,
            w - pad,
            "Fetch all owned Steam games & playtime via IPlayerService/GetOwnedGames.",
            11.5,
            scale,
            FontRole::UiRegular,
            pal.note,
        );
        y += rlh + s(16);

        // 1. SteamID64 or Vanity URL
        surf.draw_text(
            text,
            pad,
            y + ra,
            w - pad,
            "SteamID64 or Vanity URL name",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += rlh + s(6);
        draw_text_input(
            surf,
            text,
            pad,
            y,
            w - pad * 2,
            fld_h,
            account_str,
            "76561198... or custom URL name",
            focus_idx == 0,
            false,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(14);

        // 2. Steam Web API key (masked)
        surf.draw_text(
            text,
            pad,
            y + ra,
            w - pad,
            "Steam Web API key (32 hex chars; stored in keyring, never logged)",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += rlh + s(6);
        let masked: String = "•".repeat(api_key_str.chars().count());
        let placeholder = if has_saved_key {
            "(saved in keyring — enter new key to replace)"
        } else {
            "Paste 32-character Steam Web API key..."
        };
        draw_text_input(
            surf,
            text,
            pad,
            y,
            w - pad * 2,
            fld_h,
            &masked,
            placeholder,
            focus_idx == 1,
            false,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(14);

        if !status_msg.is_empty() {
            let st_el = text.elide_right(status_msg, w - pad * 2, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad,
                y + ra,
                w - pad,
                &st_el,
                11.5,
                scale,
                FontRole::UiRegular,
                if status_err { pal.danger } else { pal.note },
            );
        }

        // Bottom buttons
        let bh = s(32);
        let by = h - s(18) - bh;
        let close_w = s(90);
        let save_w = s(140);
        let forget_w = s(116);
        draw_push_button(
            surf,
            text,
            pad,
            by,
            forget_w,
            bh,
            "Forget Key",
            false,
            false,
            has_saved_key,
            pal,
            scale,
            clip,
        );
        draw_push_button(
            surf,
            text,
            w - pad - close_w,
            by,
            close_w,
            bh,
            "Close",
            false,
            false,
            true,
            pal,
            scale,
            clip,
        );
        draw_push_button(
            surf,
            text,
            w - pad - close_w - s(10) - save_w,
            by,
            save_w,
            bh,
            "Save & Sync",
            true,
            false,
            has_saved_key || !api_key_str.trim().is_empty(),
            pal,
            scale,
            clip,
        );
    };

    render_dlg(
        &mut surf,
        text,
        &pal,
        &account_str,
        &api_key_str,
        has_saved_key,
        focus_idx,
        &status_msg,
        status_err,
    );
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let mut open = true;
    while open && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;
        while let Some(ev) = stash.take().or_else(|| next_x_event(conn)) {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win_h.window {
                        dirty = true;
                    } else if ex.window == parent {
                        repaint_host();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win_h.window && cm.data.as_data32()[0] == win_h.wm_delete_window {
                        open = false;
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods: u16 = kp.state.into();
                    let ctrl = mods & u16::from(KeyButMask::CONTROL) != 0;
                    let typed: Option<String> = if ctrl && (sym == b'v' as u32 || sym == b'V' as u32) {
                        paste_from_clipboard(conn, win_h.window)
                    } else {
                        typed_char(conn, kp.detail, mods).map(String::from)
                    };
                    if sym == XK_ESCAPE {
                        open = false;
                    } else if sym == XK_TAB {
                        focus_idx = (focus_idx + 1) % 2;
                        dirty = true;
                    } else if sym == XK_BACKSPACE {
                        if focus_idx == 0 {
                            account_str.pop();
                        } else {
                            api_key_str.pop();
                        }
                        dirty = true;
                    } else if let Some(t) = typed {
                        if focus_idx == 0 {
                            account_str.push_str(&t);
                        } else {
                            api_key_str = api_key_field_append(&api_key_str, &t);
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let w = surf.width() as i32;
                    let h = surf.height() as i32;
                    let pad = s(20);
                    let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
                    let (_, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                    let fld_h = s(30);
                    let y_acc = s(18) + hlh + s(10) + rlh + s(16) + rlh + s(6);
                    let y_key = y_acc + fld_h + s(14) + rlh + s(6);
                    let bh = s(32);
                    let by = h - s(18) - bh;
                    let close_w = s(90);
                    let save_w = s(140);
                    let forget_w = s(116);

                    if py >= y_acc && py < y_acc + fld_h {
                        focus_idx = 0;
                        dirty = true;
                    } else if py >= y_key && py < y_key + fld_h {
                        focus_idx = 1;
                        dirty = true;
                    } else if py >= by && py < by + bh {
                        if px >= pad && px < pad + forget_w && has_saved_key {
                            match webapi::forget_key() {
                                Ok(()) => {
                                    has_saved_key = false;
                                    api_key_str.clear();
                                    status_msg = "Key removed and owned cache cleared.".into();
                                    status_err = false;
                                    st.reload_library();
                                }
                                Err(e) => {
                                    status_msg = e;
                                    status_err = true;
                                }
                            }
                            dirty = true;
                        } else if px >= w - pad - close_w && px < w - pad {
                            open = false;
                        } else if px >= w - pad - close_w - s(10) - save_w
                            && px < w - pad - close_w - s(10)
                        {
                            let mut ok = true;
                            if !account_str.trim().is_empty() {
                                if let Err(e) = webapi::save_account(&account_str) {
                                    status_msg = e;
                                    status_err = true;
                                    ok = false;
                                }
                            }
                            if ok && !api_key_str.trim().is_empty() {
                                if let Err(e) = webapi::save_key(&api_key_str) {
                                    status_msg = e;
                                    status_err = true;
                                    ok = false;
                                } else {
                                    has_saved_key = true;
                                    api_key_str.clear();
                                }
                            }
                            if ok {
                                match webapi::refresh(true, Some(account_str.as_str())) {
                                    Ok(v) => {
                                        let cnt = v["games"].as_array().map(Vec::len).unwrap_or(0);
                                        st.reload_library();
                                        st.say_toast(
                                            format!("Steam library synced ({cnt} owned games)."),
                                            4500,
                                            false,
                                        );
                                        open = false;
                                    }
                                    Err(e) => {
                                        status_msg = e;
                                        status_err = true;
                                    }
                                }
                            }
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if dirty && open {
            render_dlg(
                &mut surf,
                text,
                &pal,
                &account_str,
                &api_key_str,
                has_saved_key,
                focus_idx,
                &status_msg,
                status_err,
            );
            let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }
        stash = wait_x_or_signal(conn, xfd);
    }
    surf.release(conn);
    let _ = conn.unmap_window(win_h.window);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.sync();
    repaint_host();
}

// ---------------------------------------------------------------------------
// Main X11 Window + Event Loop
// ---------------------------------------------------------------------------

pub fn run_window(opts: RunOptions) -> i32 {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    let sig_pipe = sig_wake_pipe();
    if let Some((rd, wr)) = sig_pipe {
        SIG_WAKE_RD.store(rd, Ordering::SeqCst);
        SIG_WAKE_WR.store(wr, Ordering::SeqCst);
    }
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    let sock_path = ipc::socket_path(APP, false);
    let mut _inst_lock: Option<InstanceLock> = None;
    let mut ipc_server: Option<LineServer> = None;

    if !opts.standalone && opts.shot.is_none() {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lk)) => {
                _inst_lock = Some(lk);
                ipc_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let cmd = format!("SHOW\t{}", opts.initial_game.as_deref().unwrap_or(""));
                if let ipc::AskResult::Reply(_) = ipc::ask(&sock_path, &cmd, Duration::from_secs(3)) {
                    return 0;
                }
            }
            Err(_) => {}
        }
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 error: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let pkeys = PhysicalKeys::from_connection(&conn);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: no usable font found");
        return 1;
    };
    text.set_mode(match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let mut icons = IconLoader::new();
    let mut covers = CoverLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut clipboard = ClipboardManager::new(&conn).ok();

    let mut st = AppState::new(&opts);
    // Probe links (`nfua-gamemode`, `nfua-presets`, `nfua-overlay`) off the main thread!
    let (links_tx, links_rx): (mpsc::Sender<LinksSnapshot>, Receiver<LinksSnapshot>) = mpsc::channel();
    if opts.shot.is_some() {
        st.links = library::probe_links_snapshot();
    } else {
        let _ = thread::Builder::new()
            .name("nfua-games-links".into())
            .spawn(move || {
                let _ = links_tx.send(library::probe_links_snapshot());
            });
    }

    // Drift-free window geometry save/restore via WindowGeomStore (~/.config/nfua/games/windows.json)
    let geom_store = WindowGeomStore::for_app(SHORT).ok();
    let def_pw = ((DEFAULT_W as f32) * scale).round() as u32;
    let def_ph = ((DEFAULT_H as f32) * scale).round() as u32;
    let min_pw = ((MIN_W as f32) * scale).round() as u32;
    let min_ph = ((MIN_H as f32) * scale).round() as u32;
    let saved = if opts.shot.is_some() {
        SavedGeom::new(0, 0, def_pw, def_ph, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|gs| gs.load("main", scale))
            .unwrap_or_else(|| {
                let cx = ((screen.width_in_pixels as i32 - def_pw as i32) / 2).max(0);
                let cy = ((screen.height_in_pixels as i32 - def_ph as i32) / 2).max(0);
                SavedGeom::new(cx, cy, def_pw, def_ph, false, scale)
            })
    };
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_pw,
        min_ph,
    );

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let Ok(win_h) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_pw,
        min_ph,
        None,
        ev_mask,
    ) else {
        eprintln!("{APP}: failed to create window");
        return 1;
    };
    window_geom::set_window_title(&conn, win_h.window, DISPLAY_NAME);
    window_geom::set_wm_class(&conn, win_h.window, APP, APP);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut hits = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(&conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Some(ref shot_path) = opts.shot {
        let _ = surf.save_png(shot_path);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "scan_ms": st.scan.scan_ms,
                "games": st.scan.games.len(),
                "shown": st.visible_cache.len(),
                "width": ww,
                "height": wh,
                "shot": shot_path,
            })
        );
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let cover_fd = covers.wake_fd();
    let mut running = true;
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut last_geom_save = Instant::now();
    let key_table = store::key_table();
    // The links probe thread has no wakeup fd; poll for it only until it reports.
    let mut links_pending = opts.shot.is_none();

    while running && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;

        // Background links snapshot ready?
        if links_pending {
            match links_rx.try_recv() {
                Ok(snap) => {
                    st.links = snap;
                    links_pending = false;
                    dirty = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => links_pending = false,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        // Background covers decoded?
        if covers.poll_completed() {
            dirty = true;
        }
        // Toast expiration?
        if let Some(ref toast) = st.toast {
            if Instant::now() >= toast.until {
                st.toast = None;
                dirty = true;
            }
        }

        // Poll Unix IPC socket (`PING`, `SHOW`, `QUIT`, `STATUS`, `GET`, `SET`, `SETMANY`)
        if let Some(ref mut srv) = ipc_server {
            let mut want_quit = false;
            let mut want_show: Option<String> = None;
            let mut want_reload_settings = false;
            let status_snap = st.status_map();
            srv.poll_once(|line, _pid| {
                if let Some(reply) = cli::serve_hook(
                    line,
                    &key_table,
                    || nfua_common_rs::config::read(&store::settings_path()),
                    |k, v| {
                        st.settings.save_key(k, v)?;
                        want_reload_settings = true;
                        Ok(())
                    },
                    || status_snap.clone(),
                ) {
                    return Some(reply);
                }
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "QUIT" {
                    want_quit = true;
                    return Some("OK".into());
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    let g = rest.strip_prefix('\t').unwrap_or("").trim().to_string();
                    want_show = Some(g);
                    return Some("OK".into());
                }
                None
            });
            if want_reload_settings {
                st.view = st.settings.start_view.clone();
                st.show_value = st.settings.show.clone();
                st.rebuild_visible();
                dirty = true;
            }
            if let Some(g) = want_show {
                window_geom::raise_and_activate(&conn, win_h.root, win_h.window);
                if !g.is_empty() {
                    if let Some(found) = st.scan.find(&g).cloned() {
                        st.select_game(&found.id);
                    }
                }
                dirty = true;
            }
            if want_quit {
                running = false;
            }
        }

        // Coalesce MotionNotify to eliminate uncomposited hover flicker
        let mut last_motion: Option<(i32, i32, u16)> = None;

        while let Some(ev) = stash.take().or_else(|| next_x_event(&conn)) {
            match ev {
                Event::Expose(ex) if ex.window == win_h.window => {
                    dirty = true;
                }
                Event::ConfigureNotify(cn) if cn.window == win_h.window => {
                    let nw = (cn.width as u32).max(1);
                    let nh = (cn.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                    if last_geom_save.elapsed() > Duration::from_millis(500) {
                        if let (Some(ref gs), Some((ox, oy, ow, oh))) =
                            (&geom_store, window_geom::query_outer_geometry(&conn, win_h.root, win_h.window))
                        {
                            let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
                            last_geom_save = Instant::now();
                        }
                    }
                }
                Event::ClientMessage(cm) if cm.window == win_h.window => {
                    if cm.data.as_data32()[0] == win_h.wm_delete_window {
                        running = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref clip) = clipboard {
                        clip.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut clip) = clipboard {
                        clip.handle_selection_clear(&sc);
                    }
                }
                Event::LeaveNotify(_) => {
                    if st.hover_tile.is_some() || st.hover_nav.is_some() || st.hover_play {
                        st.hover_tile = None;
                        st.hover_nav = None;
                        st.hover_play = false;
                        cursors.set(&conn, win_h.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::MotionNotify(mn) if mn.event == win_h.window => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32, mn.state.into()));
                }
                Event::ButtonRelease(br) if br.event == win_h.window => {
                    if br.detail == 1 {
                        st.drag_grid_sb = None;
                        st.drag_panel_sb = None;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let (rx, ry) = (bp.root_x as i32, bp.root_y as i32);

                    // Mouse wheel (Button 4 / 5)
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let (fx, fy, fw, fh) = st.fps_rect;
                        if px >= fx && px < fx + fw && py >= fy && py < fy + fh {
                            if wheel.accept(dir, bp.time) {
                                if let Some(gid) = st.selected_id.clone() {
                                    let delta = if dir > 0 { 10 } else { -10 };
                                    st.update_profile(&gid, |p| {
                                        p.fps_cap = step_fps(p.fps_cap, delta);
                                    });
                                    dirty = true;
                                }
                            }
                            continue;
                        }
                        let step = ((56.0 * scale).round() as i32) * if dir > 0 { -1 } else { 1 };
                        let (mx, my, mw, mh) = st.mid_rect;
                        let (pxr, pyr, pwr, phr) = st.panel_rect;
                        if px >= mx && px < mx + mw && py >= my && py < my + mh {
                            st.grid_scroll = (st.grid_scroll + step).clamp(0, st.grid_max_scroll);
                            dirty = true;
                        } else if px >= pxr && px < pxr + pwr && py >= pyr && py < pyr + phr {
                            st.panel_scroll = (st.panel_scroll + step).clamp(0, st.panel_max_scroll);
                            dirty = true;
                        }
                        continue;
                    }

                    // Right-click (Button 3) -> native context menu via `show_context_menu_with_expose`
                    if bp.detail == 3 {
                        if let Some(hit) = hits.iter().rev().find(|h| h.contains(px, py)) {
                            let gid_opt = match &hit.action {
                                HitAction::GridTile(id) | HitAction::ListRow(id) => Some(id.clone()),
                                _ => None,
                            };
                            if let Some(gid) = gid_opt {
                                st.select_game(&gid);
                                hits = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);
                                let _ = surf.present(&conn, win_h.window, win_h.gc, screen.root_depth);
                                let _ = conn.flush();
                                open_game_context_menu(
                                    &conn,
                                    screen_num,
                                    win_h.window,
                                    win_h.gc,
                                    &mut surf,
                                    &mut text,
                                    &mut icons,
                                    &mut clipboard,
                                    &mut st,
                                    &gid,
                                    rx,
                                    ry,
                                    scale,
                                );
                                dirty = true;
                            }
                        }
                        continue;
                    }

                    // Left-click (Button 1)
                    if bp.detail == 1 {
                        // Commit env edit if clicking away from Env field
                        let prev_focus = st.focus;
                        let hit_clone = hits.iter().rev().find(|h| h.contains(px, py)).map(|h| h.action.clone());
                        let is_env_hit = matches!(hit_clone, Some(HitAction::EnvField));
                        if prev_focus == FocusField::Env && !is_env_hit {
                            commit_env_edit(&mut st);
                        }
                        st.focus = match hit_clone {
                            Some(HitAction::SearchBox) => FocusField::Search,
                            Some(HitAction::EnvField) => FocusField::Env,
                            _ => FocusField::Grid,
                        };
                        if let Some(action) = hit_clone {
                            handle_click_action(
                                action,
                                py,
                                rx,
                                ry,
                                &conn,
                                screen_num,
                                win_h.window,
                                win_h.gc,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut clipboard,
                                &mut st,
                                scale,
                            );
                        }
                        dirty = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == win_h.window => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods: u16 = kp.state.into();
                    let ctrl = (mods & u16::from(KeyButMask::CONTROL)) != 0;

                    if sym == XK_F1 {
                        let light = !st.effective_dark();
                        let depth = screen.root_depth;
                        let mut repaint = || {
                            let _ = surf.present(&conn, win_h.window, win_h.gc, depth);
                            let _ = conn.flush();
                        };
                        dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            win_h.window,
                            &mut text,
                            scale,
                            light,
                            &AboutInfo {
                                app_name: DISPLAY_NAME,
                                version: VERSION,
                                summary: "One launcher for Steam, Heroic, Lutris, and local games with per-game Game Mode, overlay, Proton, and 1-click Apply & Play.",
                                bullets: &[
                                    "Native Steam VDF/ACF + appinfo + Heroic + Lutris scanner",
                                    "What to play? weighted picker, optionally with not-installed games",
                                    "1-click Apply & Play for pending Steam launch options",
                                    "200% HiDPI Esports look with async cover art loading",
                                ],
                                shortcuts: &[
                                    ("Ctrl+F", "Focus search box"),
                                    ("Enter", "Play / Apply & Play selected game"),
                                    ("Arrows / Home / End", "Navigate game grid or list"),
                                    ("Menu / Right-click", "Open game context menu"),
                                    ("F5 / Ctrl+R", "Reload libraries"),
                                    ("Esc", "Clear search"),
                                    ("F1", "About Game Library"),
                                ],
                                footer: "NFUA OS — Native Rust Game Library",
                            },
                            &mut repaint,
                        );
                        dirty = true;
                        continue;
                    }
                    if ctrl && (sym == b'f' as u32 || sym == b'F' as u32) {
                        st.focus = FocusField::Search;
                        dirty = true;
                        continue;
                    }
                    if sym == XK_F5 || (ctrl && (sym == b'r' as u32 || sym == b'R' as u32)) {
                        covers.clear();
                        st.reload_library();
                        dirty = true;
                        continue;
                    }
                    if ctrl && (sym == b'q' as u32 || sym == b'Q' as u32) {
                        running = false;
                        continue;
                    }

                    match st.focus {
                        FocusField::Search => {
                            if sym == XK_ESCAPE {
                                if !st.search_text.is_empty() {
                                    st.search_text.clear();
                                    st.rebuild_visible();
                                }
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if sym == XK_BACKSPACE {
                                st.search_text.pop();
                                st.rebuild_visible();
                                dirty = true;
                            } else if sym == XK_RETURN || sym == XK_KP_ENTER || sym == XK_TAB {
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if ctrl && (sym == b'v' as u32 || sym == b'V' as u32) {
                                if let Some(ref mut clip) = clipboard {
                                    if let Some(pasted) = clip.read_text(&conn, win_h.window, false, Duration::from_millis(120)) {
                                        st.search_text.push_str(&paste_line(&pasted));
                                        st.rebuild_visible();
                                        dirty = true;
                                    }
                                }
                            } else if !ctrl {
                                if let Some(ch) = typed_char(&conn, kp.detail, mods) {
                                    st.search_text.push(ch);
                                    st.rebuild_visible();
                                    dirty = true;
                                }
                            }
                        }
                        FocusField::Env => {
                            if sym == XK_ESCAPE {
                                st.sync_env_field();
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if sym == XK_RETURN || sym == XK_KP_ENTER || sym == XK_TAB {
                                commit_env_edit(&mut st);
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if sym == XK_BACKSPACE {
                                st.env_edit_text.pop();
                                dirty = true;
                            } else if !ctrl {
                                if let Some(ch) = typed_char(&conn, kp.detail, mods) {
                                    st.env_edit_text.push(ch);
                                    dirty = true;
                                }
                            }
                        }
                        FocusField::Grid => {
                            if sym == XK_ESCAPE {
                                if !st.search_text.is_empty() {
                                    st.search_text.clear();
                                    st.rebuild_visible();
                                    dirty = true;
                                } else if st.picks_open {
                                    st.picks_open = false;
                                    dirty = true;
                                }
                            } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                                if let Some(gid) = st.selected_id.clone() {
                                    let depth = screen.root_depth;
                                    let mut repaint = || {
                                        let _ = surf.present(&conn, win_h.window, win_h.gc, depth);
                                        let _ = conn.flush();
                                    };
                                    st.trigger_play(&gid, &conn, screen_num, win_h.window, &mut text, scale, &mut repaint);
                                    dirty = true;
                                }
                            } else if sym == XK_MENU {
                                if let Some(gid) = st.selected_id.clone() {
                                    let (mx, my, _, _) = st.mid_rect;
                                    let (ox, oy, _, _) = window_geom::query_outer_geometry(&conn, win_h.root, win_h.window)
                                        .unwrap_or((wx, wy, cur_w, cur_h));
                                    open_game_context_menu(
                                        &conn,
                                        screen_num,
                                        win_h.window,
                                        win_h.gc,
                                        &mut surf,
                                        &mut text,
                                        &mut icons,
                                        &mut clipboard,
                                        &mut st,
                                        &gid,
                                        ox + mx + 80,
                                        oy + my + 80,
                                        scale,
                                    );
                                    dirty = true;
                                }
                            } else if navigate_grid_key(&mut st, sym) {
                                dirty = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Process coalesced MotionNotify once per frame
        if let Some((mx, my, state_bits)) = last_motion {
            let left_down = (state_bits & u16::from(KeyButMask::BUTTON1)) != 0;
            if left_down {
                if let Some((sb, grab)) = st.drag_grid_sb {
                    st.grid_scroll = sb.drag_scroll(my, grab);
                    dirty = true;
                } else if let Some((sb, grab)) = st.drag_panel_sb {
                    st.panel_scroll = sb.drag_scroll(my, grab);
                    dirty = true;
                }
            }
            let hit = hits.iter().rev().find(|h| h.contains(mx, my));
            let cur_kind = hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow);
            cursors.set(&conn, win_h.window, cur_kind);
            let new_hov_tile = hit.and_then(|h| match &h.action {
                HitAction::GridTile(id) | HitAction::ListRow(id) => Some(id.clone()),
                _ => None,
            });
            let new_hov_nav = hit.and_then(|h| match &h.action {
                HitAction::NavItem(k) => Some(k.clone()),
                _ => None,
            });
            let new_hov_play = hit.is_some_and(|h| matches!(h.action, HitAction::PlayBtn));
            if new_hov_tile != st.hover_tile || new_hov_nav != st.hover_nav || new_hov_play != st.hover_play {
                st.hover_tile = new_hov_tile;
                st.hover_nav = new_hov_nav;
                st.hover_play = new_hov_play;
                dirty = true;
            }
        }

        if dirty && running {
            hits = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);
            let _ = surf.present(&conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }

        // Wait cleanly in `poll(2)` on X11 fd + cover wakeup fd + IPC socket fd
        let mut pfds = Vec::with_capacity(6);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if cover_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: cover_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some((rd, _)) = sig_pipe {
            pfds.push(libc::pollfd {
                fd: rd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = ipc_server {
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
        // An event already queued inside x11rb (read while waiting for a reply) leaves the
        // socket unreadable: take it now and skip the wait instead of sleeping on it.
        stash = next_x_event(&conn);
        if stash.is_some() {
            continue;
        }
        let has_ipc_clients = ipc_server.as_ref().is_some_and(|srv| !srv.client_fds().is_empty());
        let timeout_ms = main_loop_timeout_ms(
            st.toast.as_ref().map(|t| t.until),
            links_pending,
            has_ipc_clients,
            Instant::now(),
        );
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    // Persist outer geometry cleanly on exit
    if let (Some(ref gs), Some((ox, oy, ow, oh))) =
        (&geom_store, window_geom::query_outer_geometry(&conn, win_h.root, win_h.window))
    {
        let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.flush();
    0
}

/// `poll(2)` timeout for the main loop: block forever (`-1`, 0 idle wakeups) unless a
/// toast must expire, the links probe is still running, or an IPC client is connected
/// (the server drops idle clients on its own clock).
fn main_loop_timeout_ms(
    toast_until: Option<Instant>,
    links_pending: bool,
    has_ipc_clients: bool,
    now: Instant,
) -> i32 {
    let mut t: i32 = -1;
    let mut take = |ms: i32| {
        t = if t < 0 { ms } else { t.min(ms) };
    };
    if let Some(until) = toast_until {
        let left = until.saturating_duration_since(now).as_millis();
        take((left.min(60_000) as i32).saturating_add(1));
    }
    if links_pending {
        take(100);
    }
    if has_ipc_clients {
        take(250);
    }
    t
}

#[allow(clippy::too_many_arguments)]
fn handle_click_action(
    action: HitAction,
    py: i32,
    rx: i32,
    ry: i32,
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clipboard: &mut Option<ClipboardManager>,
    st: &mut AppState,
    scale: f32,
) {
    let depth = conn.setup().roots[screen_num].root_depth;
    let light = !st.effective_dark();
    let (win_ox, win_oy) = window_geom::query_outer_geometry(conn, conn.setup().roots[screen_num].root, win)
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((rx, ry));

    match action {
        HitAction::SearchBox => {
            st.focus = FocusField::Search;
        }
        HitAction::SearchClear => {
            st.search_text.clear();
            st.rebuild_visible();
        }
        HitAction::ShowSeg(v) => {
            st.show_value = v.clone();
            let _ = st.settings.save_key("show", json!(v));
            st.grid_scroll = 0;
            st.rebuild_visible();
        }
        HitAction::SortCombo(ax, ay) => {
            let items: Vec<MenuItem> = SORTS
                .iter()
                .map(|&(k, lbl)| {
                    MenuItem::action(k, lbl).with_mark(if st.settings.sort == k {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    })
                })
                .collect();
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_ox + ax,
                win_oy + ay,
                scale,
                None,
                Some(light),
                Some(&mut repaint),
            ) {
                let _ = st.settings.save_key("sort", json!(picked));
                st.list_sort_col = "none".into();
                let _ = st.settings.save_key("list_sort", json!("none"));
                st.rebuild_visible();
            }
        }
        HitAction::TilesCombo(ax, ay) => {
            let cur = if st.settings.layout == "list" {
                "list"
            } else {
                st.settings.tile_size.as_str()
            };
            let items: Vec<MenuItem> = TILE_VIEWS
                .iter()
                .map(|&(k, lbl)| {
                    MenuItem::action(k, lbl).with_mark(if cur == k {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    })
                })
                .collect();
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_ox + ax,
                win_oy + ay,
                scale,
                None,
                Some(light),
                Some(&mut repaint),
            ) {
                if picked == "list" {
                    let _ = st.settings.save_key("layout", json!("list"));
                } else {
                    let _ = st.settings.save_key("layout", json!("tiles"));
                    let _ = st.settings.save_key("tile_size", json!(picked));
                }
                st.grid_scroll = 0;
                st.rebuild_visible();
            }
        }
        HitAction::WhatToPlay => {
            let again = st.picks_open;
            st.run_what_to_play(again, &[]);
        }
        HitAction::AddGame(ax, ay) => {
            let items = vec![
                MenuItem::action("file", "From a setup file or program..."),
                MenuItem::action("folder", "From an unpacked game folder..."),
            ];
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_ox + ax,
                win_oy + ay,
                scale,
                None,
                Some(light),
                Some(&mut repaint),
            ) {
                if picked == "file" {
                    let chosen = pick_via_filedialog(
                        false,
                        "Select Setup File or Game Program",
                        Some("Programs & Setups|*.exe;*.msi;*.sh;*.AppImage"),
                    );
                    show_installer_wizard_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        st,
                        chosen,
                        None,
                        scale,
                        &mut repaint,
                    );
                } else {
                    let chosen_dir = pick_via_filedialog(true, "Select Unpacked Game Folder", None);
                    let exe_in_dir = chosen_dir
                        .as_deref()
                        .and_then(|d| setup::find_exe_candidates(d).into_iter().next())
                        .or(chosen_dir);
                    show_installer_wizard_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        st,
                        exe_in_dir,
                        Some("add"),
                        scale,
                        &mut repaint,
                    );
                }
            }
        }
        HitAction::OpenSettings => {
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            show_settings_dialog(conn, screen_num, win, text, st, scale, &mut repaint);
        }
        HitAction::Refresh => {
            st.reload_library();
            st.say_toast(
                format!("Loaded {} games in {} ms.", st.scan.games.len(), st.scan.scan_ms),
                2500,
                false,
            );
        }
        HitAction::NavItem(view) => {
            st.view = view.clone();
            if view != "hidden" {
                let _ = st.settings.save_key("start_view", json!(view));
            }
            st.grid_scroll = 0;
            st.rebuild_visible();
        }
        HitAction::SteamSetupBtn | HitAction::SetupCardYes => {
            st.apply_all_steam_setup();
        }
        HitAction::SteamUndoBtn => {
            st.undo_all_steam_setup();
        }
        HitAction::SetupCardNo => {
            let _ = st.settings.save_key("steam_setup_asked", json!(true));
            st.say_toast("You can set up your Steam games later at the bottom left.", 4000, false);
        }
        HitAction::ConnectSteamBtn => {
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            show_connect_steam_dialog(conn, screen_num, win, text, st, scale, &mut repaint);
        }
        HitAction::PickCover(gid) => {
            st.select_game(&gid);
        }
        HitAction::PickPlay(gid) => {
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            st.trigger_play(&gid, conn, screen_num, win, text, scale, &mut repaint);
        }
        HitAction::PickSnooze(gid) => {
            let _ = store::snooze_game(&gid);
            let name = st
                .scan
                .games
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.name.clone())
                .unwrap_or_else(|| gid.clone());
            st.say_toast(format!("{name} is left out of the picks for a month."), 3000, false);
            let keep: Vec<String> = st
                .picks
                .iter()
                .filter(|p| p.id != gid)
                .map(|p| p.id.clone())
                .collect();
            st.run_what_to_play(false, &keep);
        }
        HitAction::PickToggleNotInstalled => {
            let next = !st.settings.pick_not_installed;
            let _ = st.settings.save_key("pick_not_installed", json!(next));
            st.run_what_to_play(false, &[]);
        }
        HitAction::PickShuffle => {
            st.run_what_to_play(true, &[]);
        }
        HitAction::PickClose => {
            st.picks_open = false;
        }
        HitAction::GridTile(gid) | HitAction::ListRow(gid) => {
            let is_dbl = st.last_click_gid.as_deref() == Some(gid.as_str())
                && st.last_click_time.elapsed() < Duration::from_millis(400);
            st.last_click_gid = Some(gid.clone());
            st.last_click_time = Instant::now();
            st.select_game(&gid);
            if is_dbl {
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                st.trigger_play(&gid, conn, screen_num, win, text, scale, &mut repaint);
            }
        }
        HitAction::ListHeader(col) => {
            if st.list_sort_col == col {
                st.list_sort_desc = !st.list_sort_desc;
            } else {
                st.list_sort_col = col.clone();
                st.list_sort_desc = false;
            }
            let _ = st.settings.save_key("list_sort", json!(st.list_sort_col));
            let _ = st.settings.save_key("list_sort_desc", json!(st.list_sort_desc));
            st.rebuild_visible();
        }
        HitAction::GridScrollbar(sb) => {
            if let Some((grab, jump)) = sb.on_press(sb.track_x, py) {
                if let Some(ns) = jump {
                    st.grid_scroll = ns;
                }
                st.drag_grid_sb = Some((sb, grab));
            }
        }
        HitAction::PanelScrollbar(sb) => {
            if let Some((grab, jump)) = sb.on_press(sb.track_x, py) {
                if let Some(ns) = jump {
                    st.panel_scroll = ns;
                }
                st.drag_panel_sb = Some((sb, grab));
            }
        }
        HitAction::PlayBtn => {
            if let Some(gid) = st.selected_id.clone() {
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                st.trigger_play(&gid, conn, screen_num, win, text, scale, &mut repaint);
            }
        }
        HitAction::FavToggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.favourite = !p.favourite);
            }
        }
        HitAction::PendingApplyBtn => {
            match library::apply_steam_options_to_disk(&st.scan, &st.settings, &st.profiles, true) {
                Ok(n) => {
                    st.reload_library();
                    st.say_toast(
                        format!("Applied pending Steam settings ({n} updated)."),
                        4000,
                        false,
                    );
                }
                Err(e) => st.say_toast(e, 6000, true),
            }
        }
        HitAction::GmSeg(val) => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.game_mode = val);
            }
        }
        HitAction::CpuCombo(ax, ay) => {
            if let Some(gid) = st.selected_id.clone() {
                let cur = st.profile_of(&gid).cpu_mode;
                let items: Vec<MenuItem> = CPU_MODES
                    .iter()
                    .map(|&(k, lbl)| {
                        let txt = if k == "default" {
                            match st.links.cpu_mode.as_deref() {
                                Some(c) => format!("Leave as it is (now: {c})"),
                                None => lbl.to_string(),
                            }
                        } else {
                            lbl.to_string()
                        };
                        MenuItem::action(k, txt).with_mark(if cur == k {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    win_ox + ax,
                    win_oy + ay,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                ) {
                    st.update_profile(&gid, |p| p.cpu_mode = picked);
                }
            }
        }
        HitAction::FpsUp => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.fps_cap = step_fps(p.fps_cap, 10));
            }
        }
        HitAction::FpsDown => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.fps_cap = step_fps(p.fps_cap, -10));
            }
        }
        HitAction::FpsField => {
            if let Some(gid) = st.selected_id.clone() {
                // Quick preset cycle on direct click: 0 -> 60 -> 120 -> 144 -> 160 -> 240 -> 0
                let next = match st.profile_of(&gid).fps_cap {
                    0 => 60,
                    1..=60 => 120,
                    61..=120 => 144,
                    121..=144 => 160,
                    145..=160 => 240,
                    _ => 0,
                };
                st.update_profile(&gid, |p| p.fps_cap = next);
            }
        }
        HitAction::HudCombo(ax, ay) => {
            if let Some(gid) = st.selected_id.clone() {
                let cur = st.profile_of(&gid).hud;
                let items: Vec<MenuItem> = HUD_MODES
                    .iter()
                    .map(|&(k, lbl)| {
                        let txt = if k == "default" {
                            match st.links.hud.as_deref() {
                                Some(h) => format!("Leave as it is (now: {h})"),
                                None => lbl.to_string(),
                            }
                        } else {
                            lbl.to_string()
                        };
                        MenuItem::action(k, txt).with_mark(if cur == k {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    win_ox + ax,
                    win_oy + ay,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                ) {
                    st.update_profile(&gid, |p| p.hud = picked);
                }
            }
        }
        HitAction::PresetCombo(ax, ay) => {
            if let Some(gid) = st.selected_id.clone() {
                let cur = st.profile_of(&gid).preset;
                let mut items = vec![MenuItem::action("", "None").with_mark(if cur.is_empty() {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                })];
                for p in &st.links.presets {
                    items.push(MenuItem::action(&p.id, &p.name).with_mark(if cur == p.id {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }));
                }
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    win_ox + ax,
                    win_oy + ay,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                ) {
                    st.update_profile(&gid, |p| p.preset = picked);
                }
            }
        }
        HitAction::RestoreToggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.restore_after = !p.restore_after);
            }
        }
        HitAction::SteamOptToggle => {
            if let Some(gid) = st.selected_id.clone() {
                let cur_on = {
                    let p = st.profile_of(&gid);
                    let g_has = st
                        .selected_game()
                        .is_some_and(library::has_wrapper);
                    p.steam_option == "on"
                        || (p.steam_option == "default" && (st.settings.steam_options_all || g_has))
                };
                st.update_profile(&gid, |p| {
                    p.steam_option = if cur_on { "off".into() } else { "on".into() };
                });
            }
        }
        HitAction::AdvToggle => {
            st.advanced_open = !st.advanced_open;
        }
        HitAction::CopyWrapBtn => {
            if let Some(g) = st.selected_game() {
                let lo = library::compose_launch_option(Some(g));
                if let Some(ref mut clip) = clipboard {
                    clip.set_text(conn, win, lo.clone());
                }
                st.say_toast(format!("Copied: {lo}"), 3000, false);
            }
        }
        HitAction::EnvField => {
            st.focus = FocusField::Env;
        }
        HitAction::ToolBtn(tool) => {
            if let Some(gid) = st.selected_id.clone() {
                st.trigger_tool(&gid, &tool);
            }
        }
        HitAction::Wow64Toggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| {
                    p.wow64 = if p.wow64 == "off" { "on".into() } else { "off".into() };
                });
            }
        }
        HitAction::ChooseCoverBtn => {
            if let Some(gid) = st.selected_id.clone() {
                if let Some(src) = pick_via_filedialog(
                    false,
                    "Choose Cover Image",
                    Some("Images|*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif"),
                ) {
                    let ext = src
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .filter(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"))
                        .unwrap_or_else(|| "png".into());
                    let safe_id: String = gid
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                        .collect();
                    let dest_dir = store::cache_dir().join("custom-covers");
                    let dest = dest_dir.join(format!("{safe_id}.{ext}"));
                    let copy_res = std::fs::create_dir_all(&dest_dir)
                        .and_then(|_| std::fs::copy(&src, &dest));
                    match copy_res {
                        Ok(_) => {
                            let dest_str = dest.to_string_lossy().into_owned();
                            st.update_profile(&gid, |p| p.cover = dest_str.clone());
                            st.reload_library();
                            st.say_toast("Custom cover updated.", 3000, false);
                        }
                        Err(e) => {
                            st.say_toast(format!("Could not copy cover image: {e}"), 4500, true);
                        }
                    }
                }
            }
        }
        HitAction::HideToggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.hidden = !p.hidden);
            }
        }
        HitAction::UninstallBtn => {
            if let Some(gid) = st.selected_id.clone() {
                let maybe_game = st.scan.games.iter().find(|g| g.id == gid).cloned();
                if let Some(g) = maybe_game {
                    if g.source == "steam" {
                        st.trigger_steam_action(&gid, "uninstall");
                    } else {
                        match setup::uninstall_plan(&g) {
                            Ok(plan) => {
                                let title = format!("Uninstall {}", g.name);
                                let heading = format!("Move {} to Trash?", g.name);
                                let mut body = format!(
                                    "The following will be moved to Trash:\n• {}",
                                    plan.trash
                                        .iter()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .collect::<Vec<_>>()
                                        .join("\n• ")
                                );
                                if !plan.keeps.is_empty() {
                                    body.push_str("\n\nKept untouched:\n• ");
                                    body.push_str(
                                        &plan
                                            .keeps
                                            .iter()
                                            .map(|p| p.to_string_lossy().into_owned())
                                            .collect::<Vec<_>>()
                                            .join("\n• "),
                                    );
                                }
                                let mut repaint = || {
                                    let _ = surf.present(conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                let ok = dialogs::show_confirm_dialog(
                                    conn,
                                    screen_num,
                                    win,
                                    text,
                                    scale,
                                    light,
                                    &ConfirmOpts {
                                        title: &title,
                                        heading: &heading,
                                        body: &body,
                                        confirm_label: "Uninstall",
                                        cancel_label: "Cancel",
                                        danger: true,
                                    },
                                    &mut repaint,
                                );
                                if ok {
                                    match setup::run_uninstall(&plan) {
                                        Ok(_) => {
                                            st.reload_library();
                                            st.say_toast(
                                                format!("{} moved to Trash.", g.name),
                                                4000,
                                                false,
                                            );
                                        }
                                        Err(e) => st.say_toast(e, 5000, true),
                                    }
                                }
                            }
                            Err(e) => st.say_toast(e, 5000, true),
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_game_context_menu(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clipboard: &mut Option<ClipboardManager>,
    st: &mut AppState,
    gid: &str,
    root_x: i32,
    root_y: i32,
    scale: f32,
) {
    let Some(g) = st.scan.games.iter().find(|g| g.id == gid).cloned() else {
        return;
    };
    let prof = st.profile_of(gid);
    let pending = g.source == "steam" && !g.appid.is_empty() && st.pending_steam.contains(&g.appid);
    let mut items = Vec::new();
    if !g.installed && g.source == "steam" {
        items.push(MenuItem::action("install", "Install...").with_enabled(!g.installing));
    } else {
        items.push(
            MenuItem::action("play", if pending { "Apply & Play" } else { "Play" })
                .with_enabled(!g.running),
        );
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action(
        "fav",
        if prof.favourite {
            "Remove from Favourites"
        } else {
            "Add to Favourites"
        },
    ));
    items.push(MenuItem::action(
        "hide",
        if prof.hidden { "Show in the library" } else { "Hide" },
    ));
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("tool:folder", "Open game folder").with_enabled(!g.folder.is_empty() && g.available));
    items.push(MenuItem::action("tool:prefix", "Open prefix").with_enabled(!g.prefix.is_empty()));
    items.push(MenuItem::action("tool:winecfg", "Wine settings").with_enabled(!g.prefix.is_empty() && !g.compat.is_empty()));
    items.push(MenuItem::action("tool:logs", "Logs"));
    if (g.source == "steam" && g.installed && g.available) || g.source == "local" {
        items.push(MenuItem::action("uninstall", "Uninstall..."));
    }
    if g.source == "steam" || g.source == "shortcut" {
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("copy_lo", "Copy the launch option"));
    }

    let depth = conn.setup().roots[screen_num].root_depth;
    let light = !st.effective_dark();
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };
    let Some(picked) = context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(light),
        Some(&mut repaint),
    ) else {
        return;
    };

    match picked.as_str() {
        "play" => {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            st.trigger_play(gid, conn, screen_num, win, text, scale, &mut rp);
        }
        "install" => st.trigger_steam_action(gid, "install"),
        "uninstall" => st.trigger_steam_action(gid, "uninstall"),
        "fav" => st.update_profile(gid, |p| p.favourite = !p.favourite),
        "hide" => st.update_profile(gid, |p| p.hidden = !p.hidden),
        "copy_lo" => {
            let lo = library::compose_launch_option(Some(&g));
            if let Some(ref mut clip) = clipboard {
                clip.set_text(conn, win, lo.clone());
            }
            st.say_toast(format!("Copied: {lo}"), 3000, false);
        }
        other if other.starts_with("tool:") => {
            st.trigger_tool(gid, &other[5..]);
        }
        _ => {}
    }
}

fn commit_env_edit(st: &mut AppState) {
    let Some(gid) = st.selected_id.clone() else { return };
    let val = st.env_edit_text.trim().to_string();
    match store::parse_env_pairs(&val) {
        Ok(_) => {
            if val != st.profile_of(&gid).env {
                st.update_profile(&gid, |p| p.env = val);
            }
        }
        Err(e) => {
            st.say_toast(e, 5000, true);
        }
    }
}

fn step_fps(cur: i32, delta: i32) -> i32 {
    if delta > 0 {
        if cur == 0 {
            60
        } else {
            (cur + delta).min(FPS_MAX)
        }
    } else if cur <= 10 {
        0
    } else {
        (cur + delta).max(0)
    }
}

fn navigate_grid_key(st: &mut AppState, sym: u32) -> bool {
    if st.visible_cache.is_empty() {
        return false;
    }
    let cur_pos = st
        .selected_id
        .as_deref()
        .and_then(|id| st.visible_cache.iter().position(|&gi| st.scan.games[gi].id == id))
        .unwrap_or(0) as i32;
    let cols = if st.settings.layout == "list" { 1 } else { st.visible_cols.max(1) };
    let n = st.visible_cache.len() as i32;
    let next = match sym {
        XK_LEFT => (cur_pos - 1).max(0),
        XK_RIGHT => (cur_pos + 1).min(n - 1),
        XK_UP => (cur_pos - cols).max(0),
        XK_DOWN => (cur_pos + cols).min(n - 1),
        XK_PAGE_UP => (cur_pos - cols * 3).max(0),
        XK_PAGE_DOWN => (cur_pos + cols * 3).min(n - 1),
        XK_HOME => 0,
        XK_END => n - 1,
        _ => return false,
    };
    if next != cur_pos {
        let gid = st.scan.games[st.visible_cache[next as usize]].id.clone();
        st.selected_id = Some(gid);
        st.panel_scroll = 0;
        st.sync_env_field();
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Typed text: layout-aware key decoding (US + Ukrainian layouts, Shift, Caps Lock)
// ---------------------------------------------------------------------------

// The character an X11 keysym types (None for function / modifier keys). Shared with the
// other shell apps: Latin-1, direct Unicode keysyms and the Ukrainian alphabet only.
use nfua_common_rs::xkb::keysym_to_char;

/// The character typed by a key whose core keymap row is `syms`, with modifier `state`.
/// Honours the active layout group (state bits 13-14), Shift and Caps Lock; returns None
/// while Ctrl or Alt is held, so shortcuts never type letters.
fn char_from_keysyms(syms: &[u32], state: u16) -> Option<char> {
    let shift = state & u16::from(KeyButMask::SHIFT) != 0;
    let caps = state & u16::from(KeyButMask::LOCK) != 0;
    if state & u16::from(KeyButMask::CONTROL) != 0 || state & u16::from(KeyButMask::MOD1) != 0 {
        return None;
    }
    // Core keymap columns under XKB: G1L1 G1L2 G2L1 G2L2 ... (only groups 1-2 are laid out
    // in a fixed place, which covers the US + Ukrainian setup). XKB-aware clients get the
    // group in state bits 13-14; plain core clients like this one get the second layout as
    // the group modifier (Mod5 under the server's default compat map; observed on Xvfb/Xorg).
    let mut group = usize::from((state >> 13) & 0x3);
    if group == 0 && state & u16::from(KeyButMask::MOD5) != 0 {
        group = 1;
    }
    let base = if group <= 1 && syms.get(group * 2).is_some_and(|&s| s != 0) {
        group * 2
    } else {
        0
    };
    let lower = syms.get(base).copied().unwrap_or(0);
    let upper = syms.get(base + 1).copied().filter(|&s| s != 0).unwrap_or(lower);
    let ch = keysym_to_char(if shift { upper } else { lower })?;
    if caps && ch.is_alphabetic() {
        // Caps Lock flips the case Shift would give.
        let flipped: Option<char> = if shift {
            ch.to_lowercase().next()
        } else {
            ch.to_uppercase().next()
        };
        return flipped;
    }
    Some(ch)
}

/// The character a key press types in the user's current keyboard layout. Reads the key's
/// row of the keymap at press time, so layout switches and keymap changes made while the
/// window is open are always followed.
fn typed_char(conn: &RustConnection, keycode: u8, state: u16) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    char_from_keysyms(&rep.keysyms, state)
}

/// Clipboard text for a one-line field: first line only, trimmed.
fn paste_line(raw: &str) -> String {
    raw.trim().lines().next().unwrap_or("").trim().to_string()
}

/// Read the clipboard into a dialog's one-line field (Ctrl+V).
fn paste_from_clipboard(conn: &RustConnection, win: u32) -> Option<String> {
    let clip = ClipboardManager::new(conn).ok()?;
    clip.read_text(conn, win, false, Duration::from_millis(150))
        .map(|t| paste_line(&t))
        .filter(|t| !t.is_empty())
}

/// The Steam Web API key field after typing or pasting `added`: keys are 32 hex digits, so
/// spaces, dashes and other stray characters from a pasted line are dropped (case is kept)
/// and the field stops at 40 characters.
fn api_key_field_append(current: &str, added: &str) -> String {
    let mut out = current.to_string();
    for ch in added.chars().filter(char::is_ascii_hexdigit) {
        if out.chars().count() >= 40 {
            break;
        }
        out.push(ch);
    }
    out
}

/// What the Add Game wizard's name field shows after the path changes: follows the path's
/// suggested name until the user has typed a name of their own.
fn wizard_name_after_path(current: &str, suggested: &str, user_named: bool) -> String {
    if user_named && !current.trim().is_empty() {
        current.to_string()
    } else {
        suggested.to_string()
    }
}

#[cfg(test)]
mod typed_text_tests {
    use super::*;

    #[test]
    fn lost_x_connection_is_reported_not_swallowed() {
        // An Err from poll_for_event() (X server gone) must be flagged as lost so the
        // loops exit, instead of reading as "no events" and spinning on a dead socket.
        let lost: Result<Option<Event>, x11rb::errors::ConnectionError> =
            Err(x11rb::errors::ConnectionError::UnknownError);
        assert!(matches!(sort_x_poll(lost), (None, true)));
        let idle: Result<Option<Event>, ()> = Ok(None);
        assert!(matches!(sort_x_poll(idle), (None, false)));
    }

    const SHIFT: u16 = 1;
    const LOCK: u16 = 2;
    const CTRL: u16 = 4;
    const ALT: u16 = 8;
    const GROUP2: u16 = 1 << 13;

    // Core keymap rows (G1L1 G1L2 G2L1 G2L2) as an X server reports them for US + Ukrainian.
    const KEY_E: [u32; 4] = [0x65, 0x45, 0x6d5, 0x6f5]; // e E / у У
    const KEY_QUOTE: [u32; 4] = [0x27, 0x22, 0x6a4, 0x6b4]; // ' " / є Є
    const KEY_RBRACKET: [u32; 4] = [0x5d, 0x7d, 0x6a7, 0x6b7]; // ] } / ї Ї
    const KEY_SLASH: [u32; 4] = [0x2f, 0x3f, 0x2e, 0x2c]; // / ? / . ,

    #[test]
    fn latin_honours_shift_and_caps() {
        assert_eq!(char_from_keysyms(&KEY_E, 0), Some('e'));
        assert_eq!(char_from_keysyms(&KEY_E, SHIFT), Some('E'));
        assert_eq!(char_from_keysyms(&KEY_E, LOCK), Some('E'));
        assert_eq!(char_from_keysyms(&KEY_E, LOCK | SHIFT), Some('e'));
        // Caps Lock never changes punctuation.
        assert_eq!(char_from_keysyms(&KEY_SLASH, LOCK), Some('/'));
        assert_eq!(char_from_keysyms(&KEY_SLASH, SHIFT), Some('?'));
    }

    #[test]
    fn ukrainian_layout_group_types_cyrillic() {
        assert_eq!(char_from_keysyms(&KEY_E, GROUP2), Some('у'));
        assert_eq!(char_from_keysyms(&KEY_E, GROUP2 | SHIFT), Some('У'));
        assert_eq!(char_from_keysyms(&KEY_QUOTE, GROUP2), Some('є'));
        assert_eq!(char_from_keysyms(&KEY_QUOTE, GROUP2 | SHIFT), Some('Є'));
        assert_eq!(char_from_keysyms(&KEY_RBRACKET, GROUP2), Some('ї'));
        assert_eq!(char_from_keysyms(&KEY_RBRACKET, GROUP2 | LOCK), Some('Ї'));
        assert_eq!(char_from_keysyms(&KEY_SLASH, GROUP2), Some('.'));
    }

    #[test]
    fn core_client_group_modifier_selects_second_layout() {
        // What the X server actually sends this (non-XKB) client with the Ukrainian
        // layout active: state 0x80 (Mod5), 0x81 with Shift.
        const MOD5: u16 = 0x80;
        assert_eq!(char_from_keysyms(&KEY_E, MOD5), Some('у'));
        assert_eq!(char_from_keysyms(&KEY_E, MOD5 | SHIFT), Some('У'));
        assert_eq!(char_from_keysyms(&KEY_RBRACKET, MOD5), Some('ї'));
        assert_eq!(char_from_keysyms(&KEY_E, 0), Some('e'));
    }

    #[test]
    fn shortcuts_never_type_letters() {
        assert_eq!(char_from_keysyms(&KEY_E, CTRL), None);
        assert_eq!(char_from_keysyms(&KEY_E, ALT), None);
        assert_eq!(char_from_keysyms(&KEY_E, CTRL | GROUP2), None);
    }

    #[test]
    fn single_column_and_remapped_keys() {
        // A key with only one keysym (no shifted column) still types it, also with Shift.
        assert_eq!(char_from_keysyms(&[0x6c4], 0), Some('д'));
        assert_eq!(char_from_keysyms(&[0x6c4], SHIFT), Some('д'));
        // Group 2 requested on a key with no group-2 keysyms falls back to group 1.
        assert_eq!(char_from_keysyms(&[0x31, 0x21, 0, 0], GROUP2), Some('1'));
        // Direct Unicode keysym (as on-the-fly remapping tools install them).
        assert_eq!(char_from_keysyms(&[0x0100_0491, 0x0100_0490], 0), Some('ґ'));
        assert_eq!(char_from_keysyms(&[0x0100_0491, 0x0100_0490], SHIFT), Some('Ґ'));
    }

    #[test]
    fn keysym_table_covers_ukrainian_alphabet() {
        let lower = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";
        let mut typed = String::new();
        for sym in 0x6a0u32..=0x6ff {
            if let Some(c) = keysym_to_char(sym) {
                typed.push(c);
            }
        }
        for c in lower.chars() {
            assert!(typed.contains(c), "keysym table misses '{c}'");
            let up = c.to_uppercase().next().unwrap();
            assert!(typed.contains(up), "keysym table misses '{up}'");
        }
        // Function keys and control characters type nothing.
        assert_eq!(keysym_to_char(0xff0d), None); // Return
        assert_eq!(keysym_to_char(0xff08), None); // BackSpace
        assert_eq!(keysym_to_char(0x0100_0007), None); // U+0007 bell
    }

    #[test]
    fn paste_takes_first_trimmed_line() {
        assert_eq!(paste_line("  /home/user/Games/Setup.exe \n"), "/home/user/Games/Setup.exe");
        assert_eq!(paste_line("\n first\nsecond"), "first");
        assert_eq!(paste_line("   "), "");
    }

    #[test]
    fn api_key_field_keeps_hex_and_case() {
        let key = "ABCDEF0123456789ABCDEF0123456789";
        assert_eq!(api_key_field_append("", &format!(" {key}\t")), key);
        assert_eq!(api_key_field_append("AB", "cd-ef gh"), "ABcdef");
        let long = "F".repeat(60);
        assert_eq!(api_key_field_append("", &long).len(), 40);
    }

    #[test]
    fn wizard_name_follows_path_until_user_types() {
        // Typing a path letter by letter: the suggestion keeps up (it used to freeze at "t").
        let mut name = String::new();
        for suggested in ["t", "tm", "tmp", "Epsilon"] {
            name = wizard_name_after_path(&name, suggested, false);
        }
        assert_eq!(name, "Epsilon");
        // Once the user named the game, a new path keeps that name.
        assert_eq!(wizard_name_after_path("My Game", "Setup", true), "My Game");
        // ...unless they cleared the field again.
        assert_eq!(wizard_name_after_path("", "Setup", true), "Setup");
    }

    #[test]
    fn idle_main_loop_blocks_without_timeout() {
        let now = Instant::now();
        assert_eq!(main_loop_timeout_ms(None, false, false, now), -1);
        assert_eq!(main_loop_timeout_ms(None, true, false, now), 100);
        assert_eq!(main_loop_timeout_ms(None, false, true, now), 250);
        // A toast wakes exactly when it expires (+1 ms), never in a busy loop.
        let t = main_loop_timeout_ms(Some(now + Duration::from_millis(1500)), false, false, now);
        assert_eq!(t, 1501);
        assert_eq!(main_loop_timeout_ms(Some(now), false, false, now + Duration::from_secs(5)), 1);
        assert_eq!(main_loop_timeout_ms(Some(now + Duration::from_secs(3)), true, true, now), 100);
        assert_eq!(main_loop_timeout_ms(Some(now + Duration::from_secs(9999)), false, false, now), 60_001);
    }

    #[test]
    fn letters_outside_the_ukrainian_alphabet_are_not_typed() {
        // Legacy X11 Cyrillic keysyms 0x6d9 / 0x6dc / 0x6df and their capitals are not in
        // the Ukrainian alphabet: the shared decoder never produces them.
        for ks in [0x6d9u32, 0x6dc, 0x6df, 0x6f9, 0x6fc, 0x6ff] {
            assert_eq!(char_from_keysyms(&[ks], 0), None, "{ks:#x}");
        }
    }
}
