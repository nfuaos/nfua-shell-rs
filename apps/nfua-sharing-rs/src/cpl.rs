//! Modern NFUA Settings UI for Network & Folder Sharing (`--advanced [shares|list|all]`).
//!
//! Replaces the legacy Control Panel breadcrumb + radio-button accordion with
//! crisp surface cards (`rx=8`), live status pills, modern pill toggle switches,
//! and an always-visible interactive Shared Folders card.

use crate::dbus_client::{self, FirewallState, SaveOutcome, SaveStep, ServiceState};
use crate::dialogs::{self, MsgKind, UiCtx};
use crate::icons;
use crate::shares::{self, Conf, Share, UnitStates};
use crate::theme_pal::px;
use crate::widgets::{
    self, BannerKind, ButtonStyle, PillTone, Rect, XK_PAGE_DOWN, XK_PAGE_UP,
};
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem};
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_UP,
};
use nfua_common_rs::text::FontRole;
use nfua_common_rs::theme::ThemeTarget;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchState {
    pub discovery: bool,
    pub filesharing: bool,
    pub public: bool,
    pub protected: bool,
}

impl SwitchState {
    pub fn as_json(self) -> Value {
        json!({
            "discovery": self.discovery,
            "filesharing": self.filesharing,
            "public": self.public,
            "protected": self.protected,
        })
    }
}

/// Build the ordered save step plan for applying sharing toggle changes.
pub fn build_save_plan(
    wanted: SwitchState,
    initial: SwitchState,
    fw_allowed: Option<bool>,
) -> Vec<SaveStep> {
    let mut steps = Vec::new();
    if wanted.protected != initial.protected {
        if wanted.protected {
            steps.push(SaveStep::UserGuests(false));
            steps.push(SaveStep::RootBool("SetPasswordProtected", true));
        } else {
            steps.push(SaveStep::RootBool("SetPasswordProtected", false));
            steps.push(SaveStep::UserGuests(true));
        }
    }
    if wanted.public != initial.public {
        steps.push(SaveStep::UserPublic(wanted.public));
    }
    if wanted.filesharing != initial.filesharing {
        steps.push(SaveStep::RootBool("SetFileSharing", wanted.filesharing));
    }
    if wanted.discovery != initial.discovery {
        steps.push(SaveStep::RootBool("SetDiscovery", wanted.discovery));
    }
    if wanted.filesharing != initial.filesharing || wanted.discovery != initial.discovery {
        let want_fw = wanted.filesharing || wanted.discovery;
        if Some(want_fw) != fw_allowed {
            steps.push(SaveStep::Firewall(want_fw));
        }
    }
    steps
}

/// Determine a clean human-readable access badge (`Read only` vs `Read & Write`).
fn share_access_badge(sh: &Share) -> (&'static str, bool) {
    let me_sid = shares::sid_of_me();
    let others: Vec<char> = sh
        .acl
        .iter()
        .filter(|(sid, ch)| sid != &me_sid && matches!(ch, 'R' | 'F'))
        .map(|(_, ch)| *ch)
        .collect();
    if !others.is_empty() {
        if others.contains(&'F') {
            ("Read & Write", true)
        } else {
            ("Read only", false)
        }
    } else if sh.acl.iter().any(|(_, ch)| *ch == 'F') {
        ("Read & Write", true)
    } else {
        ("Read only", false)
    }
}

/// The folder a picker printed: raw bytes (non-UTF-8 names survive), only the line ending
/// stripped (a folder name may really end with a space), and it must be a directory.
pub(crate) fn picked_dir(stdout: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let first = stdout.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let line = first.strip_suffix(b"\r").unwrap_or(first);
    if line.is_empty() {
        return None;
    }
    let p = PathBuf::from(std::ffi::OsStr::from_bytes(line));
    (p.is_absolute() && p.is_dir()).then_some(p)
}

/// Open a native folder picker (`nfua-filedialog --folder` -> `zenity` -> `kdialog`).
/// Blocks until the picker closes: call it on a worker thread, never on the X11 loop.
fn pick_folder_to_share() -> Option<PathBuf> {
    let home = shares::home_path();
    let dir_str = home.to_string_lossy().into_owned();

    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--folder",
            "--title",
            "Choose a folder to share",
            "--dir",
            &dir_str,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) = picked_dir(&out.stdout) {
                return Some(p);
            }
        }
        return None;
    }

    let with_slash = if dir_str.ends_with('/') {
        dir_str.clone()
    } else {
        format!("{dir_str}/")
    };
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--directory",
            "--title=Choose a folder to share",
            &format!("--filename={with_slash}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) = picked_dir(&out.stdout) {
                return Some(p);
            }
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getexistingdirectory",
            &dir_str,
            "--title",
            "Choose a folder to share",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) = picked_dir(&out.stdout) {
                return Some(p);
            }
        }
    }
    None
}

#[derive(Default)]
struct CplState {
    conf: Option<Conf>,
    units: UnitStates,
    gate: Option<String>,
    svc_ok: bool,
    svc: Option<ServiceState>,
    fw_state: Option<FirewallState>,
    shares: Vec<Share>,
    host: String,
    addrs: Vec<String>,
    initial: Option<SwitchState>,
    wanted: Option<SwitchState>,
    fw_errors: Vec<String>,
    busy: bool,
    copy_host_until: Option<Instant>,
    copy_share_until: Option<(usize, Instant)>,
}

impl CplState {
    fn reload(&mut self) {
        let conf = Conf::load(None);
        let units = shares::unit_states();
        let gate = shares::write_gate();
        let svc_ok = shares::service_installed() || shares::env_opt("BUS_ADDRESS").is_some();
        let svc = if svc_ok {
            dbus_client::get_service_state()
        } else {
            None
        };
        let all_shares = shares::read_shares(&conf);
        let pub_rp = std::fs::canonicalize(shares::public_dir())
            .unwrap_or_else(|_| shares::public_dir());
        let has_public = all_shares.iter().any(|s| {
            let sp = PathBuf::from(&s.path);
            std::fs::canonicalize(&sp).unwrap_or(sp) == pub_rp
        });
        let init = SwitchState {
            discovery: units.wsdd.active,
            filesharing: units.smbd.active,
            public: has_public,
            protected: conf.password_protected(),
        };
        let fw_state = dbus_client::get_firewall_state();
        self.conf = Some(conf);
        self.units = units;
        self.gate = gate;
        self.svc_ok = svc_ok;
        self.svc = svc;
        self.fw_state = Some(fw_state);
        self.shares = all_shares;
        self.host = shares::hostname();
        self.addrs = shares::addresses();
        self.initial = Some(init);
        self.wanted = Some(init);
    }

    fn is_dirty(&self) -> bool {
        self.wanted != self.initial
    }

    fn needs_root_shield(&self) -> bool {
        let (Some(w), Some(i)) = (self.wanted, self.initial) else {
            return false;
        };
        let fw_allowed = self.fw_state.as_ref().and_then(FirewallState::allowed_opt);
        build_save_plan(w, i, fw_allowed)
            .iter()
            .any(|s| matches!(s, SaveStep::RootBool(..) | SaveStep::Firewall(..)))
    }

    fn root_allowed(&self) -> bool {
        self.gate.is_none() && self.svc_ok && !self.busy
    }

    fn discovery_enabled(&self) -> bool {
        self.root_allowed() && self.units.wsdd.installed
    }

    fn filesharing_enabled(&self) -> bool {
        self.root_allowed() && self.units.smbd.installed
    }

    fn protected_enabled(&self) -> bool {
        self.root_allowed()
    }

    fn public_enabled(&self) -> bool {
        let us_ok = self
            .conf
            .as_ref()
            .map(|c| shares::usershare_dir_state(c) == "ok")
            .unwrap_or(false);
        self.gate.is_none() && !self.busy && us_ok && shares::public_dir().is_dir()
    }

    fn password_note(&self) -> (String, &'static str) {
        let user = shares::me();
        match &self.svc {
            None => (
                format!("Network password for {user}: unknown (system helper not installed)."),
                "Set password...",
            ),
            Some(s) => match s.has_password {
                None => (
                    format!("Network password for {user}: unknown (Samba not installed)."),
                    "Set password...",
                ),
                Some(true) => (
                    format!("Network password for {user}: configured (other PCs sign in as {user})."),
                    "Change password...",
                ),
                Some(false) => (
                    format!("Network password for {user}: not set yet."),
                    "Set password...",
                ),
            },
        }
    }

    fn banners(&self) -> Vec<(BannerKind, String)> {
        let mut out = Vec::new();
        if !self.units.smbd.installed {
            out.push((
                BannerKind::Info,
                "Samba (smbd) isn't installed: install the 'samba' package to enable file sharing."
                    .to_string(),
            ));
        }
        if !self.units.wsdd.installed {
            out.push((
                BannerKind::Info,
                "wsdd-server isn't installed: install 'wsdd-server' to enable automatic network discovery."
                    .to_string(),
            ));
        }
        if !self.svc_ok {
            out.push((
                BannerKind::Info,
                "The sharing system helper isn't installed, so administrator toggles are disabled."
                    .to_string(),
            ));
        }
        if let Some(ref c) = self.conf {
            let st = shares::usershare_dir_state(c);
            if st != "ok" {
                out.push((BannerKind::Info, shares::usershare_problem_text(st).to_string()));
            }
        }
        if let Some(ref g) = self.gate {
            out.push((BannerKind::Info, g.clone()));
        }
        if !self.fw_errors.is_empty() {
            out.push((
                BannerKind::Warn,
                format!(
                    "Sharing settings were saved, but the firewall wasn't updated: {} \
                     Allow File and Printer Sharing in NFUA Firewall so other PCs can connect.",
                    self.fw_errors.join(" ")
                ),
            ));
        }
        out
    }

    fn status_map(&self, ctx: &UiCtx) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("busy".into(), json!(self.busy));
        if let Some(w) = self.wanted {
            m.insert("wanted".into(), w.as_json());
        }
        if let Some(i) = self.initial {
            m.insert("initial".into(), i.as_json());
        }
        m.insert(
            "firewall".into(),
            json!(self
                .fw_state
                .as_ref()
                .map(|f| f.as_status_str())
                .unwrap_or("unknown")),
        );
        m.insert("firewall_errors".into(), json!(self.fw_errors));
        let eff_mode = if ctx.palette().light { "light" } else { "dark" };
        m.insert("theme".into(), json!(eff_mode));
        m.insert("theme_which".into(), json!(ThemeTarget::Apps.as_str()));
        m
    }
}

#[derive(Default, Clone)]
struct ShareRowHit {
    idx: usize,
    row_rect: Rect,
    copy_btn: Rect,
    stop_btn: Rect,
}

#[derive(Default, Clone)]
struct CplHit {
    refresh_btn: Rect,
    copy_host_btn: Rect,
    toggle_disc: Rect,
    toggle_fs: Rect,
    toggle_prot: Rect,
    toggle_pub: Rect,
    pw_btn: Rect,
    add_share_btn: Rect,
    share_rows: Vec<ShareRowHit>,
    save_btn: Rect,
    cancel_btn: Rect,
    scroll_track: Rect,
    scroll_thumb: Option<Rect>,
    content_h: i32,
    viewport_h: i32,
    shares_sec_y: i32,
}

/// Draw a modern Settings toggle row inside a card; returns `(row_height, toggle_hit_rect)`.
#[allow(clippy::too_many_arguments)]
fn draw_toggle_setting_row(
    surf: &mut ShmSurface,
    ctx: &mut UiCtx,
    x: i32,
    y: i32,
    w: i32,
    title: &str,
    badge: Option<(&str, PillTone)>,
    desc: &str,
    on: bool,
    enabled: bool,
    mx: i32,
    my: i32,
    clip_top: i32,
    clip_bot: i32,
) -> (i32, Rect) {
    let scale = ctx.scale;
    let pal = ctx.palette();
    let pad_x = px(16, scale);
    let pad_y = px(12, scale);
    let sw_w = px(42, scale);
    let sw_h = px(22, scale);
    let lbl_w = px(28, scale);
    let right_w = lbl_w + px(10, scale) + sw_w;
    let text_w = (w - pad_x * 2 - right_w - px(16, scale)).max(px(140, scale));

    let (_, title_lh) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
    let desc_h = widgets::measure_wrapped_height(&mut ctx.text, text_w, desc, 11.5, scale, FontRole::UiRegular);
    let inner_h = (title_lh + px(4, scale) + desc_h).max(sw_h);
    let row_h = inner_h + pad_y * 2;

    let sw_x = x + w - pad_x - sw_w;
    let sw_y = y + (row_h - sw_h) / 2;
    let toggle_hit = Rect::new(sw_x - lbl_w - px(10, scale), sw_y - px(6, scale), right_w + px(4, scale), sw_h + px(12, scale));

    if y + row_h > clip_top && y < clip_bot {
        let tx = x + pad_x;
        let (asc_t, _) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
        let title_col = if enabled { pal.cp_text } else { pal.disabled_text };
        if y + pad_y + title_lh >= clip_top && y + pad_y <= clip_bot {
            surf.draw_text(
                &mut ctx.text,
                tx,
                y + pad_y + asc_t,
                tx + text_w,
                title,
                13.0,
                scale,
                FontRole::UiBold,
                title_col,
            );
            if let Some((b_txt, b_tone)) = badge {
                let tw = widgets::text_width(&mut ctx.text, title, 13.0, scale, FontRole::UiBold);
                let pw = widgets::measure_pill_width(&mut ctx.text, b_txt, false, scale);
                let ph = px(18, scale);
                let px_pos = tx + tw + px(8, scale);
                if px_pos + pw <= tx + text_w + px(8, scale) {
                    let pr = Rect::new(px_pos, y + pad_y + (title_lh - ph) / 2, pw, ph);
                    widgets::draw_pill_clipped(
                        surf,
                        &mut ctx.text,
                        pr,
                        b_txt,
                        b_tone,
                        false,
                        scale,
                        &pal,
                        clip_top,
                        clip_bot,
                    );
                }
            }
        }
        widgets::draw_wrapped_clipped(
            surf,
            &mut ctx.text,
            tx,
            y + pad_y + title_lh + px(3, scale),
            text_w,
            desc,
            11.5,
            scale,
            FontRole::UiRegular,
            if enabled { pal.cp_dim } else { pal.disabled_text },
            clip_top,
            clip_bot,
        );

        let state_lbl = if on { "On" } else { "Off" };
        let lby = widgets::center_baseline(&mut ctx.text, sw_y, sw_h, 11.5, scale, FontRole::UiBold);
        if lby >= clip_top && lby <= clip_bot + px(12, scale) {
            let lw = widgets::text_width(&mut ctx.text, state_lbl, 11.5, scale, FontRole::UiBold);
            surf.draw_text(
                &mut ctx.text,
                sw_x - px(10, scale) - lw,
                lby,
                sw_x - px(4, scale),
                state_lbl,
                11.5,
                scale,
                FontRole::UiBold,
                if !enabled {
                    pal.disabled_text
                } else if on {
                    pal.accent
                } else {
                    pal.cp_dim
                },
            );
        }
        let hov = enabled && toggle_hit.contains(mx, my) && my >= clip_top && my <= clip_bot;
        icons::draw_toggle_switch_clipped(
            surf, sw_x, sw_y, sw_w, sw_h, on, enabled, hov, &pal, clip_top, clip_bot,
        );
    }

    (row_h, toggle_hit)
}

/// Launch the modern Network & Folder Sharing window (`--advanced [shares|list|all]`).
pub fn run_advanced_settings(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    expand: Option<&str>,
    keys_table: &KeyTable,
) -> i32 {
    let scale = ctx.scale;
    let sock_path = ipc::socket_path(shares::APP, false);
    let mut _inst_lock: Option<InstanceLock> = None;
    let mut line_server: Option<LineServer> = None;

    if !ctx.standalone && ctx.shot_path.is_none() {
        match InstanceLock::acquire_app(shares::APP) {
            Ok(Some(lock)) => {
                _inst_lock = Some(lock);
                line_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let msg = format!("SHOW\t{}", expand.unwrap_or(""));
                if ipc::hand_over(
                    &sock_path,
                    &msg,
                    Duration::from_secs(8),
                    Duration::from_secs(2),
                )
                .is_some()
                {
                    return 0;
                }
                return 1;
            }
            Err(_) => {}
        }
    }

    let mut st = CplState::default();
    st.reload();

    // Sized to fit cleanly on 1366x768 @ 100%, 1920x1080 @ 150%, and 3840x2160 @ 200%
    let def_w = px(820, scale).max(560) as u32;
    let def_h = if expand == Some("all-open") && ctx.shot_path.is_some() {
        px(960, scale) as u32
    } else {
        px(660, scale).max(440) as u32
    };
    let min_w = px(560, scale) as u32;
    let min_h = px(420, scale) as u32;

    let store = WindowGeomStore::for_app(shares::ID).ok();
    let screen = &conn.setup().roots[screen_num];
    let cx = ((screen.width_in_pixels as i32) - (def_w as i32)) / 2;
    let cy = ((screen.height_in_pixels as i32) - (def_h as i32)) / 2;
    let saved = if ctx.shot_path.is_some() {
        SavedGeom::new(cx.max(0), cy.max(0), def_w, def_h, false, scale)
    } else {
        store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(cx.max(0), cy.max(0), def_w, def_h, false, scale))
    };
    let (wx, wy, ww, wh) =
        window_geom::clamp_to_workarea(conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h);

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::PROPERTY_CHANGE;
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, mask,
    ) else {
        return 1;
    };
    window_geom::set_window_title(conn, win.window, "Network & Folder Sharing");
    window_geom::set_wm_class(conn, win.window, shares::APP, "NfuaSharing");
    icons::set_window_icon(conn, win.window, &mut ctx.icons);

    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return 1;
    };

    let mut cur_w = ww as i32;
    let mut cur_h = wh as i32;
    let mut scroll_y: i32 = 0;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;
    let mut dragging_sb = false;
    let mut drag_sb_off = 0i32;
    let mut last_click: Option<(Instant, usize)> = None;
    let mut save_rx: Option<Receiver<SaveOutcome>> = None;
    // The folder picker runs on a worker thread so this window keeps repainting meanwhile.
    let mut pick_rx: Option<Receiver<Option<PathBuf>>> = None;

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  st: &CplState,
                  w: i32,
                  h: i32,
                  scroll_y: &mut i32,
                  mx: i32,
                  my: i32|
     -> CplHit {
        let pal = ctx.palette();
        let scale = ctx.scale;
        let line_t = px(1, scale).max(1);
        let now = Instant::now();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.cp_page);

        let header_h = px(68, scale);
        let footer_h = px(54, scale);
        let view_top = header_h;
        let view_bot = (h - footer_h).max(header_h + px(80, scale));
        let view_h = view_bot - view_top;
        let sb_w = px(12, scale);
        let mut hit = CplHit {
            viewport_h: view_h,
            ..Default::default()
        };

        let pad_x = px(22, scale);
        let cw = (w - pad_x * 2 - sb_w).max(px(280, scale));
        let card_x = pad_x;
        let card_gap = px(14, scale);
        let host = if st.host.is_empty() {
            "WORKSTATION"
        } else {
            st.host.as_str()
        };
        let wanted = st.wanted.unwrap_or(SwitchState {
            discovery: false,
            filesharing: false,
            public: false,
            protected: true,
        });

        let mut y = view_top + px(16, scale) - *scroll_y;
        let start_y = y;

        // ---------------- Alerts / Banners (if any) ----------------
        for (kind, txt) in st.banners() {
            let bh = widgets::measure_banner_height(&mut ctx.text, cw, &txt, false, scale);
            widgets::draw_banner(
                surf,
                &mut ctx.text,
                Rect::new(card_x, y, cw, bh),
                kind,
                &txt,
                false,
                scale,
                &pal,
                view_top,
                view_bot,
            );
            y += bh + px(10, scale);
        }

        // ---------------- Card 1: Live Status Banner Card ----------------
        {
            let pad_i = px(16, scale);
            let pill_h = px(24, scale);
            let pill_gap = px(8, scale);
            let inner_w = (cw - pad_i * 2).max(px(160, scale));

            let disc_pill = if !st.units.wsdd.installed {
                ("Discovery (wsdd): Not installed", PillTone::Off)
            } else if st.units.wsdd.active {
                ("Discovery (wsdd): On", PillTone::Ok)
            } else {
                ("Discovery (wsdd): Off", PillTone::Off)
            };
            let fs_pill = if !st.units.smbd.installed {
                ("File Sharing (smbd): Not installed", PillTone::Off)
            } else if st.units.smbd.active {
                ("File Sharing (smbd): Running", PillTone::Ok)
            } else {
                ("File Sharing (smbd): Stopped", PillTone::Off)
            };
            let fw_pill = match st.fw_state.as_ref() {
                Some(FirewallState::Allowed) => ("Firewall: Allowed", PillTone::Ok),
                Some(FirewallState::Blocked) => ("Firewall: Blocked", PillTone::Danger),
                Some(FirewallState::NotInstalled) => ("Firewall: Not installed", PillTone::Off),
                _ => ("Firewall: Unknown", PillTone::Off),
            };
            let pills = [disc_pill, fs_pill, fw_pill];

            // Pre-layout pills with wrapping so narrow viewports stay clean
            let mut pill_pos: Vec<(i32, i32, i32, &str, PillTone)> = Vec::with_capacity(3);
            let mut px_cur = 0;
            let mut py_cur = 0;
            for &(lbl, tone) in &pills {
                let pw = widgets::measure_pill_width(&mut ctx.text, lbl, true, scale).min(inner_w);
                if px_cur > 0 && px_cur + pw > inner_w {
                    px_cur = 0;
                    py_cur += pill_h + px(6, scale);
                }
                pill_pos.push((px_cur, py_cur, pw, lbl, tone));
                px_cur += pw + pill_gap;
            }
            let pills_total_h = py_cur + pill_h;
            let top_row_h = px(46, scale);
            let bot_pad_y = px(12, scale);
            let status_card_h = top_row_h + line_t + bot_pad_y * 2 + pills_total_h;
            let card_r = Rect::new(card_x, y, cw, status_card_h);
            widgets::draw_card_clipped(surf, card_r, scale, &pal, view_top, view_bot);

            // Top row: This PC on LAN: \\<HOST>  +  Copy path pill button
            let copy_lbl = if st.copy_host_until.map_or(false, |t| now < t) {
                "Copied ✓"
            } else {
                "Copy path"
            };
            let copy_w = widgets::measure_pill_button_width(&mut ctx.text, copy_lbl, false, scale);
            let copy_h = px(26, scale);
            let copy_r = Rect::new(
                card_r.right() - pad_i - copy_w,
                card_r.y + (top_row_h - copy_h) / 2,
                copy_w,
                copy_h,
            );
            hit.copy_host_btn = copy_r;

            if card_r.y + top_row_h > view_top && card_r.y < view_bot {
                let lx = card_r.x + pad_i;
                let max_tx = copy_r.x - px(10, scale);
                let lby = widgets::center_baseline(&mut ctx.text, card_r.y, top_row_h, 12.5, scale, FontRole::UiRegular);
                let prefix = "This PC on LAN:  ";
                let pw = widgets::text_width(&mut ctx.text, prefix, 12.0, scale, FontRole::UiRegular);
                if lby >= view_top && lby <= view_bot + px(14, scale) {
                    surf.draw_text(
                        &mut ctx.text,
                        lx,
                        lby,
                        max_tx,
                        prefix,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.cp_dim,
                    );
                    let unc = format!("\\\\{host}");
                    let uw = widgets::text_width(&mut ctx.text, &unc, 13.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        &mut ctx.text,
                        lx + pw,
                        lby,
                        max_tx,
                        &unc,
                        13.5,
                        scale,
                        FontRole::UiBold,
                        pal.cp_head,
                    );
                    if let Some(first_ip) = st.addrs.first() {
                        let ip_str = format!("  ·  {first_ip}");
                        if lx + pw + uw + px(40, scale) < max_tx {
                            surf.draw_text(
                                &mut ctx.text,
                                lx + pw + uw,
                                lby,
                                max_tx,
                                &ip_str,
                                11.5,
                                scale,
                                FontRole::UiRegular,
                                pal.cp_dim,
                            );
                        }
                    }
                }
                widgets::draw_button_clipped(
                    surf,
                    &mut ctx.text,
                    &mut ctx.icons,
                    copy_r,
                    copy_lbl,
                    ButtonStyle {
                        enabled: true,
                        hovered: copy_r.contains(mx, my) && my >= view_top && my <= view_bot,
                        pill: true,
                        ..Default::default()
                    },
                    scale,
                    &pal,
                    view_top,
                    view_bot,
                );
            }

            // Hairline divider
            let div_y = card_r.y + top_row_h;
            if div_y >= view_top && div_y < view_bot {
                surf.fill_rect(card_r.x + pad_i, div_y, inner_w, line_t, pal.divider);
            }

            // Status pills row
            let pills_y0 = div_y + line_t + bot_pad_y;
            for (rx, ry, pw, lbl, tone) in pill_pos {
                let pr = Rect::new(card_r.x + pad_i + rx, pills_y0 + ry, pw, pill_h);
                widgets::draw_pill_clipped(
                    surf,
                    &mut ctx.text,
                    pr,
                    lbl,
                    tone,
                    true,
                    scale,
                    &pal,
                    view_top,
                    view_bot,
                );
            }

            y += status_card_h + card_gap;
        }

        // ---------------- Card 2: Modern Settings Card (Pill Toggles) ----------------
        {
            let pad_i = px(16, scale);
            let inner_w = (cw - pad_i * 2).max(px(160, scale));
            let sw_w = px(42, scale);
            let lbl_w = px(28, scale);
            let right_w = lbl_w + px(10, scale) + sw_w;
            let text_w = (cw - pad_i * 2 - right_w - px(16, scale)).max(px(140, scale));
            let (_, title_lh) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
            let pad_y = px(12, scale);
            let sw_h = px(22, scale);

            let disc_desc = format!(
                "Make {host} visible to other computers on your local network using wsdd."
            );
            let fs_desc = "Run the Samba server (smbd) and configure Private network firewall rules when saved.";
            let prot_desc = "Require account login to access shared folders — recommended.";
            let (pw_txt, pw_lbl) = st.password_note();
            let pw_bw = widgets::measure_pill_button_width(&mut ctx.text, pw_lbl, true, scale);
            let pw_bh = px(26, scale);
            let pw_tw = (inner_w - pw_bw - px(12, scale)).max(px(120, scale));
            let pw_sub_h = widgets::measure_wrapped_height(&mut ctx.text, pw_tw, &pw_txt, 11.5, scale, FontRole::UiRegular).max(pw_bh) + px(14, scale);
            let pub_desc = format!(
                "Share ~/Public as \\\\{host}\\{} for quick drop-box access on your network.",
                shares::PUBLIC_NAME
            );
            let iso_desc = "Discovery and file sharing stay off on untrusted Public networks (SMB 2/3 signing enforced).";
            let iso_badge_lbl = "Always off on Public";
            let iso_badge_w = widgets::measure_pill_width(&mut ctx.text, iso_badge_lbl, true, scale);
            let iso_tw = (cw - pad_i * 2 - iso_badge_w - px(16, scale)).max(px(120, scale));

            let measure_row = |ctx: &mut UiCtx, desc: &str, tw: i32| -> i32 {
                let dh = widgets::measure_wrapped_height(&mut ctx.text, tw, desc, 11.5, scale, FontRole::UiRegular);
                (title_lh + px(4, scale) + dh).max(sw_h) + pad_y * 2
            };

            let r1_h = measure_row(ctx, &disc_desc, text_w);
            let r2_h = measure_row(ctx, fs_desc, text_w);
            let r3_h = measure_row(ctx, prot_desc, text_w) + pw_sub_h;
            let r4_h = measure_row(ctx, &pub_desc, text_w);
            let r5_h = measure_row(ctx, iso_desc, iso_tw);

            let card_h = r1_h + line_t + r2_h + line_t + r3_h + line_t + r4_h + line_t + r5_h;
            let card_r = Rect::new(card_x, y, cw, card_h);
            widgets::draw_card_clipped(surf, card_r, scale, &pal, view_top, view_bot);

            let mut cy = card_r.y;
            let draw_div = |surf: &mut ShmSurface, dy: i32| {
                if dy >= view_top && dy < view_bot {
                    surf.fill_rect(card_r.x + pad_i, dy, inner_w, line_t, pal.divider);
                }
            };

            // Row 1: Network discovery
            let (h1, hit1) = draw_toggle_setting_row(
                surf,
                ctx,
                card_r.x,
                cy,
                card_r.w,
                "Network discovery",
                None,
                &disc_desc,
                wanted.discovery,
                st.discovery_enabled(),
                mx,
                my,
                view_top,
                view_bot,
            );
            hit.toggle_disc = hit1;
            cy += h1;
            draw_div(surf, cy);
            cy += line_t;

            // Row 2: File sharing (Private networks)
            let (h2, hit2) = draw_toggle_setting_row(
                surf,
                ctx,
                card_r.x,
                cy,
                card_r.w,
                "File sharing (Private networks)",
                None,
                fs_desc,
                wanted.filesharing,
                st.filesharing_enabled(),
                mx,
                my,
                view_top,
                view_bot,
            );
            hit.toggle_fs = hit2;
            cy += h2;
            draw_div(surf, cy);
            cy += line_t;

            // Row 3: Password-protected sharing + inline password status & Set/Change button
            let prot_badge = if wanted.protected {
                Some(("Recommended", PillTone::Ok))
            } else {
                Some(("Guest access open", PillTone::Danger))
            };
            let (h3_top, hit3) = draw_toggle_setting_row(
                surf,
                ctx,
                card_r.x,
                cy,
                card_r.w,
                "Password-protected sharing",
                prot_badge,
                prot_desc,
                wanted.protected,
                st.protected_enabled(),
                mx,
                my,
                view_top,
                view_bot,
            );
            hit.toggle_prot = hit3;
            cy += h3_top;

            // Sub-strip inside Row 3 for Samba account password status + button
            let sub_r = Rect::new(
                card_r.x + pad_i,
                cy - px(2, scale),
                inner_w,
                pw_sub_h - px(8, scale),
            );
            if sub_r.bottom() > view_top && sub_r.y < view_bot {
                let sr = (6.0 * scale).max(3.0);
                icons::fill_rounded_rect_clipped(
                    surf,
                    sub_r.x,
                    sub_r.y,
                    sub_r.w,
                    sub_r.h,
                    sr,
                    pal.card_sub,
                    view_top,
                    view_bot,
                );
                let pw_btn_r = Rect::new(
                    sub_r.right() - px(8, scale) - pw_bw,
                    sub_r.y + (sub_r.h - pw_bh) / 2,
                    pw_bw,
                    pw_bh,
                );
                hit.pw_btn = pw_btn_r;
                let tx = sub_r.x + px(10, scale);
                let avail_w = (pw_btn_r.x - tx - px(10, scale)).max(px(80, scale));
                let th = widgets::measure_wrapped_height(&mut ctx.text, avail_w, &pw_txt, 11.5, scale, FontRole::UiRegular);
                widgets::draw_wrapped_clipped(
                    surf,
                    &mut ctx.text,
                    tx,
                    sub_r.y + (sub_r.h - th) / 2,
                    avail_w,
                    &pw_txt,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                    view_top,
                    view_bot,
                );
                widgets::draw_button_clipped(
                    surf,
                    &mut ctx.text,
                    &mut ctx.icons,
                    pw_btn_r,
                    pw_lbl,
                    ButtonStyle {
                        enabled: st.root_allowed(),
                        hovered: pw_btn_r.contains(mx, my) && my >= view_top && my <= view_bot,
                        shield: true,
                        pill: true,
                        ..Default::default()
                    },
                    scale,
                    &pal,
                    view_top,
                    view_bot,
                );
            } else {
                hit.pw_btn = Rect::default();
            }
            cy += pw_sub_h;
            draw_div(surf, cy);
            cy += line_t;

            // Row 4: Public folder sharing
            let (h4, hit4) = draw_toggle_setting_row(
                surf,
                ctx,
                card_r.x,
                cy,
                card_r.w,
                "Public folder sharing",
                None,
                &pub_desc,
                wanted.public,
                st.public_enabled(),
                mx,
                my,
                view_top,
                view_bot,
            );
            hit.toggle_pub = hit4;
            cy += h4;
            draw_div(surf, cy);
            cy += line_t;

            // Row 5: Guest / Public network isolation (compact safety status row)
            if cy + r5_h > view_top && cy < view_bot {
                let tx = card_r.x + pad_i;
                let (asc_t, _) = widgets::line_metrics(&mut ctx.text, 13.0, scale, FontRole::UiBold);
                if cy + pad_y + title_lh >= view_top && cy + pad_y <= view_bot {
                    surf.draw_text(
                        &mut ctx.text,
                        tx,
                        cy + pad_y + asc_t,
                        tx + iso_tw,
                        "Guest & Public network isolation",
                        13.0,
                        scale,
                        FontRole::UiBold,
                        pal.cp_text,
                    );
                }
                widgets::draw_wrapped_clipped(
                    surf,
                    &mut ctx.text,
                    tx,
                    cy + pad_y + title_lh + px(3, scale),
                    iso_tw,
                    iso_desc,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                    view_top,
                    view_bot,
                );
                let pill_h = px(24, scale);
                let pr = Rect::new(
                    card_r.right() - pad_i - iso_badge_w,
                    cy + (r5_h - pill_h) / 2,
                    iso_badge_w,
                    pill_h,
                );
                widgets::draw_pill_clipped(
                    surf,
                    &mut ctx.text,
                    pr,
                    iso_badge_lbl,
                    PillTone::Ok,
                    true,
                    scale,
                    &pal,
                    view_top,
                    view_bot,
                );
            }

            y += card_h + card_gap;
        }

        // ---------------- Card 3: Prominent Shared Folders Interactive Card ----------------
        {
            hit.shares_sec_y = y - start_y;
            let pad_i = px(16, scale);
            let inner_w = (cw - pad_i * 2).max(px(160, scale));
            let hdr_h = px(48, scale);
            let share_row_h = px(56, scale);
            let empty_h = px(78, scale);
            let body_h = if st.shares.is_empty() {
                empty_h
            } else {
                (st.shares.len() as i32) * share_row_h
            };
            let card_h = hdr_h + line_t + body_h;
            let card_r = Rect::new(card_x, y, cw, card_h);
            widgets::draw_card_clipped(surf, card_r, scale, &pal, view_top, view_bot);

            // Header: "Shared folders (N)" pill + bright accent "+ Share folder..." button
            let add_lbl = "+ Share folder...";
            let add_w = widgets::measure_button_width(&mut ctx.text, add_lbl, false, scale);
            let add_h = px(28, scale);
            let add_r = Rect::new(
                card_r.right() - pad_i - add_w,
                card_r.y + (hdr_h - add_h) / 2,
                add_w,
                add_h,
            );
            hit.add_share_btn = add_r;

            if card_r.y + hdr_h > view_top && card_r.y < view_bot {
                let count_pill_lbl = format!("Shared folders ({})", st.shares.len());
                let cp_w = widgets::measure_pill_width(&mut ctx.text, &count_pill_lbl, false, scale);
                let cp_h = px(24, scale);
                let cp_r = Rect::new(
                    card_r.x + pad_i,
                    card_r.y + (hdr_h - cp_h) / 2,
                    cp_w.min((add_r.x - card_r.x - pad_i - px(10, scale)).max(px(80, scale))),
                    cp_h,
                );
                widgets::draw_pill_clipped(
                    surf,
                    &mut ctx.text,
                    cp_r,
                    &count_pill_lbl,
                    if st.shares.is_empty() { PillTone::Off } else { PillTone::Badge },
                    false,
                    scale,
                    &pal,
                    view_top,
                    view_bot,
                );

                widgets::draw_button_clipped(
                    surf,
                    &mut ctx.text,
                    &mut ctx.icons,
                    add_r,
                    add_lbl,
                    ButtonStyle {
                        enabled: st.gate.is_none() && !st.busy,
                        hovered: add_r.contains(mx, my) && my >= view_top && my <= view_bot,
                        primary: true,
                        ..Default::default()
                    },
                    scale,
                    &pal,
                    view_top,
                    view_bot,
                );
            }

            let div_y = card_r.y + hdr_h;
            if div_y >= view_top && div_y < view_bot {
                surf.fill_rect(card_r.x + pad_i, div_y, inner_w, line_t, pal.divider);
            }

            let mut ry = div_y + line_t;
            if st.shares.is_empty() {
                if ry + empty_h > view_top && ry < view_bot {
                    let ic_sz = px(24, scale);
                    let msg = "No folders shared yet — click '+ Share folder...' or right-click any folder in Explorer.";
                    let msg_w = (inner_w - ic_sz - px(14, scale)).max(px(120, scale));
                    let th = widgets::measure_wrapped_height(&mut ctx.text, msg_w, msg, 12.0, scale, FontRole::UiRegular);
                    let iy = ry + (empty_h - ic_sz) / 2;
                    if iy >= view_top && iy + ic_sz <= view_bot {
                        icons::draw_folder(surf, card_r.x + pad_i, iy, ic_sz, &pal);
                    }
                    widgets::draw_wrapped_clipped(
                        surf,
                        &mut ctx.text,
                        card_r.x + pad_i + ic_sz + px(12, scale),
                        ry + (empty_h - th) / 2,
                        msg_w,
                        msg,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.cp_dim,
                        view_top,
                        view_bot,
                    );
                }
            } else {
                let ic_sz = px(24, scale);
                let btn_h = px(26, scale);
                let stop_lbl = "Stop sharing";
                let stop_w = widgets::measure_pill_button_width(&mut ctx.text, stop_lbl, false, scale);

                for (idx, sh) in st.shares.iter().enumerate() {
                    if idx > 0 && ry >= view_top && ry < view_bot {
                        surf.fill_rect(card_r.x + pad_i, ry, inner_w, line_t, pal.divider);
                    }
                    let row_r = Rect::new(card_r.x + line_t, ry, card_r.w - line_t * 2, share_row_h);
                    let is_copied = st
                        .copy_share_until
                        .map_or(false, |(i, t)| i == idx && now < t);
                    let copy_lbl = if is_copied { "Copied ✓" } else { "Copy \\\\path" };
                    let copy_w = widgets::measure_pill_button_width(&mut ctx.text, copy_lbl, false, scale);

                    let stop_r = Rect::new(
                        card_r.right() - pad_i - stop_w,
                        ry + (share_row_h - btn_h) / 2,
                        stop_w,
                        btn_h,
                    );
                    let copy_r = Rect::new(
                        stop_r.x - px(8, scale) - copy_w,
                        ry + (share_row_h - btn_h) / 2,
                        copy_w,
                        btn_h,
                    );
                    hit.share_rows.push(ShareRowHit {
                        idx,
                        row_rect: row_r,
                        copy_btn: copy_r,
                        stop_btn: stop_r,
                    });

                    if row_r.bottom() > view_top && row_r.y < view_bot {
                        let row_hov = row_r.contains(mx, my) && my >= view_top && my <= view_bot;
                        if row_hov {
                            let hy0 = (row_r.y + line_t).max(view_top);
                            let hy1 = (row_r.bottom() - line_t).min(view_bot);
                            if hy1 > hy0 {
                                surf.fill_rect(row_r.x + px(4, scale), hy0, row_r.w - px(8, scale), hy1 - hy0, pal.card_sub);
                            }
                        }

                        let ix = card_r.x + pad_i;
                        let iy = ry + (share_row_h - ic_sz) / 2;
                        if iy >= view_top && iy + ic_sz <= view_bot {
                            icons::draw_shared_folder(surf, ix, iy, ic_sz, &pal);
                        }

                        let tx = ix + ic_sz + px(12, scale);
                        let max_tx = (copy_r.x - px(10, scale)).max(tx + px(40, scale));
                        let (asc_n, lh_n) = widgets::line_metrics(&mut ctx.text, 12.5, scale, FontRole::UiBold);
                        let (asc_p, _) = widgets::line_metrics(&mut ctx.text, 11.5, scale, FontRole::UiRegular);
                        let top_y = ry + px(9, scale);
                        let bot_y = top_y + lh_n + px(3, scale);

                        if top_y + lh_n >= view_top && top_y <= view_bot {
                            let nw = widgets::text_width(&mut ctx.text, &sh.name, 12.5, scale, FontRole::UiBold);
                            surf.draw_text(
                                &mut ctx.text,
                                tx,
                                top_y + asc_n,
                                max_tx,
                                &sh.name,
                                12.5,
                                scale,
                                FontRole::UiBold,
                                pal.cp_text,
                            );

                            let (acc_lbl, is_rw) = share_access_badge(sh);
                            let acc_w = widgets::measure_pill_width(&mut ctx.text, acc_lbl, false, scale);
                            let badge_h = px(18, scale);
                            let mut bx = tx + nw + px(8, scale);
                            if bx + acc_w <= max_tx {
                                let ar = Rect::new(bx, top_y + (lh_n - badge_h) / 2, acc_w, badge_h);
                                widgets::draw_pill_clipped(
                                    surf,
                                    &mut ctx.text,
                                    ar,
                                    acc_lbl,
                                    if is_rw { PillTone::Badge } else { PillTone::Off },
                                    false,
                                    scale,
                                    &pal,
                                    view_top,
                                    view_bot,
                                );
                                bx += acc_w + px(6, scale);
                            }
                            if sh.guest_ok {
                                let gw = widgets::measure_pill_width(&mut ctx.text, "Guests", false, scale);
                                if bx + gw <= max_tx {
                                    let gr = Rect::new(bx, top_y + (lh_n - badge_h) / 2, gw, badge_h);
                                    widgets::draw_pill_clipped(
                                        surf,
                                        &mut ctx.text,
                                        gr,
                                        "Guests",
                                        PillTone::Danger,
                                        false,
                                        scale,
                                        &pal,
                                        view_top,
                                        view_bot,
                                    );
                                }
                            }
                        }
                        if bot_y + asc_p >= view_top && bot_y <= view_bot {
                            surf.draw_text(
                                &mut ctx.text,
                                tx,
                                bot_y + asc_p,
                                max_tx,
                                &sh.path,
                                11.5,
                                scale,
                                FontRole::UiRegular,
                                pal.cp_dim,
                            );
                        }

                        widgets::draw_button_clipped(
                            surf,
                            &mut ctx.text,
                            &mut ctx.icons,
                            copy_r,
                            copy_lbl,
                            ButtonStyle {
                                enabled: true,
                                hovered: copy_r.contains(mx, my) && my >= view_top && my <= view_bot,
                                pill: true,
                                ..Default::default()
                            },
                            scale,
                            &pal,
                            view_top,
                            view_bot,
                        );
                        widgets::draw_button_clipped(
                            surf,
                            &mut ctx.text,
                            &mut ctx.icons,
                            stop_r,
                            stop_lbl,
                            ButtonStyle {
                                enabled: st.gate.is_none() && !st.busy,
                                hovered: stop_r.contains(mx, my) && my >= view_top && my <= view_bot,
                                danger: true,
                                pill: true,
                                ..Default::default()
                            },
                            scale,
                            &pal,
                            view_top,
                            view_bot,
                        );
                    }
                    ry += share_row_h;
                }
            }

            y += card_h + px(18, scale);
        }

        let content_h = (y - start_y + px(16, scale)).max(view_h);
        hit.content_h = content_h;
        let max_scroll = (content_h - view_h).max(0);
        if *scroll_y > max_scroll {
            *scroll_y = max_scroll;
        }

        // Slim vertical scrollbar
        hit.scroll_track = Rect::new(w - sb_w, view_top, sb_w, view_h);
        hit.scroll_thumb = widgets::draw_scrollbar(
            surf,
            hit.scroll_track,
            content_h,
            view_h,
            *scroll_y,
            hit.scroll_track.contains(mx, my),
            scale,
            &pal,
        );

        // ---- Modern Fixed Header (overdraws anything scrolled past top) ----
        surf.fill_rect(0, 0, w, header_h, pal.cp_strip);
        surf.fill_rect(0, header_h - line_t, w, line_t, pal.cp_addr_line);

        let ref_sz = px(28, scale);
        let ref_r = Rect::new(w - pad_x - ref_sz, (header_h - ref_sz) / 2, ref_sz, ref_sz);
        hit.refresh_btn = ref_r;

        let prof_lbl = "Private Network";
        let prof_w = widgets::measure_pill_width(&mut ctx.text, prof_lbl, true, scale);
        let prof_h = px(24, scale);
        let prof_r = Rect::new(
            ref_r.x - px(8, scale) - prof_w,
            (header_h - prof_h) / 2,
            prof_w,
            prof_h,
        );
        widgets::draw_pill_clipped(
            surf,
            &mut ctx.text,
            prof_r,
            prof_lbl,
            PillTone::Badge,
            true,
            scale,
            &pal,
            0,
            header_h,
        );
        widgets::draw_button_clipped(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            ref_r,
            "↻",
            ButtonStyle {
                enabled: !st.busy,
                hovered: ref_r.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
            0,
            header_h,
        );

        let ic_sz = px(32, scale);
        let ix = pad_x;
        let iy = (header_h - ic_sz) / 2;
        icons::draw_shared_folder(surf, ix, iy, ic_sz, &pal);
        let htx = ix + ic_sz + px(12, scale);
        let h_max_x = (prof_r.x - px(12, scale)).max(htx + px(80, scale));
        let (asc_h, lh_h) = widgets::line_metrics(&mut ctx.text, 16.0, scale, FontRole::UiBold);
        let (asc_s, lh_s) = widgets::line_metrics(&mut ctx.text, 11.5, scale, FontRole::UiRegular);
        let blk_h = lh_h + px(2, scale) + lh_s;
        let hy0 = (header_h - blk_h) / 2;
        surf.draw_text(
            &mut ctx.text,
            htx,
            hy0 + asc_h,
            h_max_x,
            "Network & Folder Sharing",
            16.0,
            scale,
            FontRole::UiBold,
            pal.cp_head,
        );
        surf.draw_text(
            &mut ctx.text,
            htx,
            hy0 + lh_h + px(2, scale) + asc_s,
            h_max_x,
            "Share folders on your local network safely with Samba and automatic discovery.",
            11.5,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );

        // ---- Modern Fixed Bottom Bar (overdraws anything scrolled past bottom) ----
        let sy = h - footer_h;
        surf.fill_rect(0, sy, w, footer_h, pal.cp_strip);
        surf.fill_rect(0, sy, w, line_t, pal.cp_addr_line);

        let is_dirty = st.is_dirty();
        let needs_shield = st.needs_root_shield();
        let bh = px(30, scale);
        let by = sy + (footer_h - bh) / 2;
        let close_lbl = if is_dirty { "Cancel" } else { "Close" };
        let close_w = widgets::measure_button_width(&mut ctx.text, close_lbl, false, scale);
        let save_lbl = if st.busy {
            "Waiting for permission..."
        } else {
            "Save changes"
        };
        let save_w = widgets::measure_button_width(&mut ctx.text, save_lbl, needs_shield, scale);

        hit.cancel_btn = Rect::new(w - pad_x - close_w, by, close_w, bh);
        hit.save_btn = Rect::new(hit.cancel_btn.x - px(8, scale) - save_w, by, save_w, bh);

        // Left status / dirty indicator
        let status_max_x = (hit.save_btn.x - px(12, scale)).max(pad_x + px(40, scale));
        if st.busy {
            let sby = widgets::center_baseline(&mut ctx.text, sy, footer_h, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                &mut ctx.text,
                pad_x,
                sby,
                status_max_x,
                "Waiting for administrator permission...",
                11.5,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        } else if is_dirty {
            let dlbl = "Unsaved changes";
            let dw = widgets::measure_pill_width(&mut ctx.text, dlbl, true, scale);
            let dh = px(22, scale);
            let dr = Rect::new(pad_x, sy + (footer_h - dh) / 2, dw.min(status_max_x - pad_x), dh);
            widgets::draw_pill_clipped(
                surf,
                &mut ctx.text,
                dr,
                dlbl,
                PillTone::Badge,
                true,
                scale,
                &pal,
                sy,
                h,
            );
        } else {
            let hint = if st.gate.is_some() {
                "Read-only preview"
            } else {
                "All changes saved"
            };
            let sby = widgets::center_baseline(&mut ctx.text, sy, footer_h, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                &mut ctx.text,
                pad_x,
                sby,
                status_max_x,
                hint,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        }

        widgets::draw_button_clipped(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            hit.save_btn,
            save_lbl,
            ButtonStyle {
                enabled: is_dirty && st.gate.is_none() && !st.busy,
                hovered: hit.save_btn.contains(mx, my),
                primary: is_dirty,
                shield: needs_shield,
                ..Default::default()
            },
            scale,
            &pal,
            sy,
            h,
        );
        widgets::draw_button_clipped(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            hit.cancel_btn,
            close_lbl,
            ButtonStyle {
                enabled: true,
                hovered: hit.cancel_btn.contains(mx, my),
                ..Default::default()
            },
            scale,
            &pal,
            sy,
            h,
        );

        let _ = surf.present(conn, win.window, win.gc, win.depth);
        hit
    };

    let mut hit = render(&mut surf, ctx, &st, cur_w, cur_h, &mut scroll_y, -1, -1);
    if matches!(expand, Some("shares") | Some("list")) && ctx.shot_path.is_none() {
        let max_s = (hit.content_h - hit.viewport_h).max(0);
        scroll_y = hit.shares_sec_y.min(max_s);
        hit = render(&mut surf, ctx, &st, cur_w, cur_h, &mut scroll_y, -1, -1);
    }

    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return 0;
    }

    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let cfg_path = shares::settings_path();
    let mut should_quit = false;

    'ev: while !should_quit {
        let mut dirty = false;

        // Expire transient "Copied ✓" pill labels cleanly
        let now = Instant::now();
        if let Some(t) = st.copy_host_until {
            if now >= t {
                st.copy_host_until = None;
                dirty = true;
            }
        }
        if let Some((_, t)) = st.copy_share_until {
            if now >= t {
                st.copy_share_until = None;
                dirty = true;
            }
        }

        // Check async save worker completion
        if let Some(ref rx) = save_rx {
            if let Ok(outcome) = rx.try_recv() {
                save_rx = None;
                st.busy = false;
                st.fw_errors = outcome.fw_errors.clone();
                st.reload();
                if !outcome.errors.is_empty() {
                    let msg = format!(
                        "Not every change was saved.\n\n{}",
                        outcome.errors.join("\n")
                    );
                    let mut repaint = || {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    };
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        ctx,
                        "Network & Folder Sharing",
                        &msg,
                        MsgKind::Error,
                        &mut repaint,
                    );
                    dirty = true;
                } else if !outcome.fw_errors.is_empty() {
                    scroll_y = 0;
                    dirty = true;
                } else {
                    dirty = true;
                }
            }
        }

        // Folder picker finished: open Network access for the chosen folder.
        let picked = match pick_rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(res)) => {
                pick_rx = None;
                res
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                pick_rx = None;
                None
            }
            _ => None,
        };
        if let Some(picked) = picked {
            if st.gate.is_none() && !st.busy {
                let mut repaint = || {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                };
                dialogs::run_network_access(conn, screen_num, ctx, &picked, Some(&mut repaint));
                st.reload();
                dirty = true;
            }
        }

        // Handle IPC Unix socket requests (STATUS, GET, SET, SETMANY, SHOW, PING, QUIT)
        if let Some(ref mut srv) = line_server {
            let status_snapshot = st.status_map(ctx);
            let mut new_theme_setting: Option<String> = None;
            srv.poll_once(|line, _pid| {
                let hook_reply = cli::serve_hook(
                    line,
                    keys_table,
                    || config::read(&cfg_path),
                    |k, v| {
                        let mut changes = Map::new();
                        changes.insert(k.to_string(), v.clone());
                        config::merge_write(&cfg_path, &changes, &[], false)?;
                        if k == "theme" {
                            if let Some(s) = v.as_str() {
                                new_theme_setting = Some(s.to_string());
                                dirty = true;
                            }
                        }
                        Ok(())
                    },
                    || status_snapshot.clone(),
                );
                if let Some(r) = hook_reply {
                    return Some(r);
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    let part = rest.trim();
                    if matches!(part, "shares" | "list") {
                        let max_s = (hit.content_h - hit.viewport_h).max(0);
                        scroll_y = hit.shares_sec_y.min(max_s);
                    }
                    window_geom::raise_and_activate(conn, win.root, win.window);
                    dirty = true;
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    should_quit = true;
                    return Some("OK".to_string());
                }
                None
            });
            if let Some(ts) = new_theme_setting {
                ctx.theme_setting = ts;
            }
        }
        if should_quit {
            break 'ev;
        }

        // Drain X11 events
        while let Some(ev) = ctx.poll_event(conn) {
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    if dragging_sb {
                        if let Some(thumb) = hit.scroll_thumb {
                            let usable = (hit.scroll_track.h - thumb.h).max(1);
                            let rel = (hover_my - drag_sb_off - hit.scroll_track.y).clamp(0, usable);
                            let max_s = (hit.content_h - hit.viewport_h).max(0);
                            scroll_y = ((rel as f64 / usable as f64) * max_s as f64).round() as i32;
                        }
                    } else {
                        let view_top = px(68, scale);
                        let view_bot = cur_h - px(54, scale);
                        let in_body = hover_my >= view_top && hover_my <= view_bot;
                        let on_interactive = hit.refresh_btn.contains(hover_mx, hover_my)
                            || hit.cancel_btn.contains(hover_mx, hover_my)
                            || (st.is_dirty() && st.gate.is_none() && hit.save_btn.contains(hover_mx, hover_my))
                            || (in_body
                                && (hit.copy_host_btn.contains(hover_mx, hover_my)
                                    || (st.discovery_enabled() && hit.toggle_disc.contains(hover_mx, hover_my))
                                    || (st.filesharing_enabled() && hit.toggle_fs.contains(hover_mx, hover_my))
                                    || (st.protected_enabled() && hit.toggle_prot.contains(hover_mx, hover_my))
                                    || (st.public_enabled() && hit.toggle_pub.contains(hover_mx, hover_my))
                                    || (st.root_allowed() && hit.pw_btn.contains(hover_mx, hover_my))
                                    || (st.gate.is_none() && hit.add_share_btn.contains(hover_mx, hover_my))
                                    || hit.share_rows.iter().any(|r| {
                                        r.copy_btn.contains(hover_mx, hover_my)
                                            || (st.gate.is_none() && r.stop_btn.contains(hover_mx, hover_my))
                                    })));
                        let kind = if st.busy {
                            CursorKind::Wait
                        } else if on_interactive {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        };
                        cursors.set(conn, win.window, kind);
                    }
                    dirty = true;
                }
                Event::LeaveNotify(e) if e.event == win.window => {
                    hover_mx = -1;
                    hover_my = -1;
                    dirty = true;
                }
                Event::ButtonPress(e) if e.event == win.window => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        let step = px(18, scale);
                        let max_s = (hit.content_h - hit.viewport_h).max(0);
                        scroll_y = (scroll_y - dir * step).clamp(0, max_s);
                        dirty = true;
                    } else if e.detail == 1 {
                        if let Some(thumb) = hit.scroll_thumb {
                            if thumb.contains(mx, my) {
                                dragging_sb = true;
                                drag_sb_off = my - thumb.y;
                            } else if hit.scroll_track.contains(mx, my) {
                                let max_s = (hit.content_h - hit.viewport_h).max(0);
                                let step = (hit.viewport_h * 3) / 4;
                                if my < thumb.y {
                                    scroll_y = (scroll_y - step).max(0);
                                } else {
                                    scroll_y = (scroll_y + step).min(max_s);
                                }
                                dirty = true;
                            }
                        }
                    } else if e.detail == 3 {
                        let view_top = px(68, scale);
                        let view_bot = cur_h - px(54, scale);
                        if my >= view_top && my <= view_bot {
                            for row in &hit.share_rows {
                                if row.row_rect.contains(mx, my) {
                                    let idx = row.idx;
                                    let sh_path = st.shares[idx].path.clone();
                                    let sh_np = shares::network_path(&st.shares[idx].name, None);
                                    let can_edit = st.gate.is_none();
                                    let items = vec![
                                        MenuItem::action("adv", "Advanced Sharing...")
                                            .with_enabled(can_edit),
                                        MenuItem::action("copy", "Copy network path"),
                                        MenuItem::Separator,
                                        MenuItem::action("stop", "Stop sharing")
                                            .with_enabled(can_edit)
                                            .with_danger(),
                                    ];
                                    let (ox, oy) = dialogs::window_origin(conn, win.root, win.window);
                                    let light = ctx.palette().light;
                                    let mut repaint = || {
                                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    };
                                    if let Some(act) = show_context_menu_with_expose(
                                        conn,
                                        screen_num,
                                        &mut ctx.text,
                                        &mut ctx.icons,
                                        &items,
                                        ox + mx,
                                        oy + my,
                                        scale,
                                        None,
                                        Some(light),
                                        Some(&mut repaint),
                                    ) {
                                        match act.as_str() {
                                            "copy" => {
                                                clip.set_text(conn, win.window, sh_np);
                                                st.copy_share_until =
                                                    Some((idx, Instant::now() + Duration::from_secs(2)));
                                            }
                                            "adv" if can_edit => {
                                                let mut rp2 = || {
                                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                                };
                                                dialogs::run_advanced_sharing(
                                                    conn,
                                                    screen_num,
                                                    ctx,
                                                    Path::new(&sh_path),
                                                    Some(&mut rp2),
                                                );
                                                st.reload();
                                            }
                                            "stop" if can_edit => {
                                                let mut rp2 = || {
                                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                                };
                                                dialogs::run_stop_sharing(
                                                    conn,
                                                    screen_num,
                                                    ctx,
                                                    Path::new(&sh_path),
                                                    Some(&mut rp2),
                                                );
                                                st.reload();
                                            }
                                            _ => {}
                                        }
                                    }
                                    dirty = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    if dragging_sb {
                        dragging_sb = false;
                        continue;
                    }
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    let view_top = px(68, scale);
                    let view_bot = cur_h - px(54, scale);

                    if hit.cancel_btn.contains(mx, my) {
                        if st.is_dirty() {
                            st.wanted = st.initial;
                            dirty = true;
                        } else {
                            break 'ev;
                        }
                    } else if hit.refresh_btn.contains(mx, my) && !st.busy {
                        st.fw_errors.clear();
                        st.reload();
                        dirty = true;
                    } else if hit.save_btn.contains(mx, my)
                        && st.is_dirty()
                        && st.gate.is_none()
                        && !st.busy
                    {
                        if let (Some(w), Some(i)) = (st.wanted, st.initial) {
                            let fw_allowed = st.fw_state.as_ref().and_then(FirewallState::allowed_opt);
                            let steps = build_save_plan(w, i, fw_allowed);
                            if steps.is_empty() {
                                st.initial = st.wanted;
                                dirty = true;
                            } else {
                                let turning_prot_off = steps.iter().any(|s| {
                                    matches!(s, SaveStep::RootBool("SetPasswordProtected", false))
                                });
                                let proceed = if turning_prot_off {
                                    let guest_shares = st
                                        .conf
                                        .as_ref()
                                        .map(shares::own_share_network_paths)
                                        .unwrap_or_default();
                                    let mut repaint = || {
                                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    };
                                    dialogs::show_protection_off_dialog(
                                        conn,
                                        screen_num,
                                        ctx,
                                        &guest_shares,
                                        &mut repaint,
                                    )
                                } else {
                                    true
                                };
                                if proceed {
                                    st.busy = true;
                                    st.fw_errors.clear();
                                    save_rx = Some(dbus_client::spawn_save_steps(steps));
                                    dirty = true;
                                }
                            }
                        }
                    } else if my >= view_top && my <= view_bot {
                        if hit.copy_host_btn.contains(mx, my) {
                            let host = if st.host.is_empty() {
                                "WORKSTATION"
                            } else {
                                st.host.as_str()
                            };
                            clip.set_text(conn, win.window, format!("\\\\{host}"));
                            st.copy_host_until = Some(Instant::now() + Duration::from_secs(2));
                            dirty = true;
                        } else if st.discovery_enabled() && hit.toggle_disc.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.discovery = !w.discovery;
                                dirty = true;
                            }
                        } else if st.filesharing_enabled() && hit.toggle_fs.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.filesharing = !w.filesharing;
                                dirty = true;
                            }
                        } else if st.protected_enabled() && hit.toggle_prot.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.protected = !w.protected;
                                dirty = true;
                            }
                        } else if st.public_enabled() && hit.toggle_pub.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.public = !w.public;
                                dirty = true;
                            }
                        } else if st.root_allowed() && hit.pw_btn.contains(mx, my) {
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            dialogs::run_password_dialog(conn, screen_num, ctx, Some(&mut repaint));
                            st.svc = dbus_client::get_service_state();
                            dirty = true;
                        } else if st.gate.is_none()
                            && !st.busy
                            && hit.add_share_btn.contains(mx, my)
                        {
                            if pick_rx.is_none() {
                                let (tx, rx) = std::sync::mpsc::channel();
                                std::thread::spawn(move || {
                                    let _ = tx.send(pick_folder_to_share());
                                });
                                pick_rx = Some(rx);
                            }
                        } else {
                            for row in &hit.share_rows {
                                let idx = row.idx;
                                if row.copy_btn.contains(mx, my) {
                                    if let Some(sh) = st.shares.get(idx) {
                                        let np = shares::network_path(&sh.name, None);
                                        clip.set_text(conn, win.window, np);
                                        st.copy_share_until =
                                            Some((idx, Instant::now() + Duration::from_secs(2)));
                                        dirty = true;
                                    }
                                    break;
                                } else if st.gate.is_none()
                                    && !st.busy
                                    && row.stop_btn.contains(mx, my)
                                {
                                    if let Some(p) = st.shares.get(idx).map(|s| PathBuf::from(&s.path))
                                    {
                                        let mut repaint = || {
                                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                                        };
                                        dialogs::run_stop_sharing(
                                            conn,
                                            screen_num,
                                            ctx,
                                            &p,
                                            Some(&mut repaint),
                                        );
                                        st.reload();
                                        dirty = true;
                                    }
                                    break;
                                } else if row.row_rect.contains(mx, my) {
                                    let now_c = Instant::now();
                                    let dbl = last_click.map_or(false, |(t, prev)| {
                                        prev == idx && now_c.duration_since(t) < Duration::from_millis(400)
                                    });
                                    last_click = Some((now_c, idx));
                                    if dbl && st.gate.is_none() {
                                        if let Some(p) =
                                            st.shares.get(idx).map(|s| PathBuf::from(&s.path))
                                        {
                                            let mut repaint = || {
                                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                                            };
                                            dialogs::run_advanced_sharing(
                                                conn,
                                                screen_num,
                                                ctx,
                                                &p,
                                                Some(&mut repaint),
                                            );
                                            st.reload();
                                            dirty = true;
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    let max_s = (hit.content_h - hit.viewport_h).max(0);
                    match sym {
                        XK_ESCAPE => {
                            break 'ev;
                        }
                        XK_F5 => {
                            st.fw_errors.clear();
                            st.reload();
                            dirty = true;
                        }
                        XK_F1 => {
                            let light = ctx.palette().light;
                            let info = nfua_common_rs::dialogs::AboutInfo {
                                app_name: "NFUA Network & Folder Sharing",
                                version: "0.1.0",
                                summary: "Modern local-network folder sharing powered by Samba usershares and wsdd discovery.",
                                bullets: &[
                                    "Samba usershares with strict folder safety checks",
                                    "Password-protected private networks by default",
                                    "Polkit-gated root service (io.github.nfuaos.Sharing1)",
                                ],
                                shortcuts: &[
                                    ("F5", "Refresh sharing and firewall status"),
                                    ("Up / Down", "Scroll sharing options"),
                                    ("PageUp / PageDown", "Scroll by page"),
                                    ("Esc", "Close window"),
                                ],
                                footer: "NFUA OS",
                            };
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            nfua_common_rs::dialogs::show_about_dialog(
                                conn,
                                screen_num,
                                win.window,
                                &mut ctx.text,
                                scale,
                                light,
                                &info,
                                &mut repaint,
                            );
                            dirty = true;
                        }
                        XK_DOWN => {
                            scroll_y = (scroll_y + px(40, scale)).min(max_s);
                            dirty = true;
                        }
                        XK_UP => {
                            scroll_y = (scroll_y - px(40, scale)).max(0);
                            dirty = true;
                        }
                        XK_PAGE_DOWN => {
                            scroll_y = (scroll_y + (hit.viewport_h * 3) / 4).min(max_s);
                            dirty = true;
                        }
                        XK_PAGE_UP => {
                            scroll_y = (scroll_y - (hit.viewport_h * 3) / 4).max(0);
                            dirty = true;
                        }
                        XK_HOME => {
                            scroll_y = 0;
                            dirty = true;
                        }
                        XK_END => {
                            scroll_y = max_s;
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }

        if ctx.refresh_theme() {
            dirty = true;
        }
        if dirty {
            hit = render(&mut surf, ctx, &st, cur_w, cur_h, &mut scroll_y, hover_mx, hover_my);
        }

        // Sleep until X11, the IPC socket, the theme watch or the next deadline wakes us:
        // no fixed tick while idle.
        let mut ipc_fds: Vec<std::os::fd::RawFd> = Vec::new();
        let mut ipc_tick: Option<Instant> = None;
        if let Some(ref srv) = line_server {
            ipc_fds.push(srv.listener_fd());
            let clients = srv.client_fds();
            if !clients.is_empty() {
                // A silent client is dropped after 5 s, which needs a tick to notice.
                ipc_tick = Some(Instant::now() + Duration::from_secs(1));
            }
            ipc_fds.extend(clients);
        }
        let wait_ms = dialogs::idle_timeout_ms(
            Instant::now(),
            &[st.copy_host_until, st.copy_share_until.map(|(_, t)| t), ipc_tick],
            save_rx.is_some() || pick_rx.is_some(),
            ctx.theme_watched(),
        );
        dialogs::wait_x11_or_timeout(conn, ctx, true, &ipc_fds, wait_ms);
    }

    if let Some(ref st_geom) = store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, win.root, win.window)
        {
            let _ = st_geom.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}
