//! Main `System Properties` 5-tab X11 window (`420x486` logical -> `840x972` @ 200% HiDPI),
//! zero-flicker MIT-SHM rendering, live `ThemeCache` dark/light switching, `WindowGeomStore`,
//! `CursorManager`, `WheelCoalescer`, `ClipboardManager`, `context_menu`, `dialogs`, and
//! non-blocking IPC socket handling (`SHOW`, `TAB`, `OPEN`, `STATUS`, `GET`, `SET`, `QUIT`).

use crate::palette::{self, Palette};
use crate::sysbus::{self, HelperClient, HostnamedClient, SystemdClient};
use crate::sysinfo::{self, BackupRow, ComputerInfo, RemoteState};
use crate::ui_dialogs::{
    log_change, show_env_vars_dialog, show_message_dialog, show_name_changes_dialog,
    show_performance_dialog, show_profiles_dialog, show_red_warning_dialog, show_startup_dialog,
    MsgIcon, UiCtx,
};
use crate::widgets::{
    draw_button, draw_checkbox, draw_group_box, draw_link_button, draw_tab_widget, draw_table,
    draw_text_input, draw_wrapped_text, spx, Rect, TableRowData, TableState, TextInputState,
    UI_FONT_LPX,
};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const TABS: [&str; 5] = ["name", "hardware", "advanced", "protection", "remote"];
pub const TAB_TITLES: [&str; 5] = [
    "Computer Name",
    "Hardware",
    "Advanced",
    "System Protection",
    "Remote",
];

const XK_F1: u32 = 0xffbe;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone)]
pub enum LaunchTarget {
    Tab(usize),
    Dialog(String),
}

pub fn settings_path() -> PathBuf {
    nfua_common_rs::paths::config_dir("sysprop")
        .unwrap_or_else(|_| {
            nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config)
                .join("nfua")
                .join("sysprop")
        })
        .join("settings.json")
}

pub fn app_keys() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "the look: follow the shell, or pin Dark / Light",
        ),
    );
    t.insert(
        "import_all",
        KeySpec::bool(
            true,
            "the sign-in importer also applies your other ~/.config/environment.d files to programs started from the desktop (off: only 99-nfua-sysprop.conf)",
        ),
    );
    t
}

pub fn effective_mode(theme_setting: &str, cache: &ThemeCache) -> ThemeMode {
    match theme_setting {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => cache.snapshot().mode(ThemeTarget::Apps),
    }
}

#[derive(Default)]
struct MainHits {
    tabs: Vec<Rect>,
    // Name tab
    desc_input: Rect,
    full_name: Rect,
    workgroup: Rect,
    btn_netid: Rect,
    btn_change: Rect,
    link_tidy: Rect,
    // Hardware tab
    btn_devmgr: Rect,
    // Advanced tab
    btn_perf: Rect,
    btn_profiles: Rect,
    btn_startup: Rect,
    btn_env: Rect,
    // Protection tab
    btn_restore: Rect,
    backups_table: Rect,
    btn_configure: Rect,
    btn_create: Rect,
    // Remote tab
    btn_sun_install: Rect,
    chk_sun_auto: Rect,
    btn_sun_toggle: Rect,
    btn_sun_webui: Rect,
    btn_sun_fw: Rect,
    btn_moonlight: Rect,
    btn_rem_services: Rect,
    // Strip
    btn_ok: Rect,
    btn_cancel: Rect,
    btn_apply: Rect,
}

#[derive(Clone)]
enum ProtRow {
    Restore(Value),
    Backup(BackupRow),
}

struct AppState {
    active_tab: usize,
    theme_setting: String,
    import_all: bool,
    gate: Option<String>,
    helper_installed: bool,
    info: ComputerInfo,
    pretty0: String,
    pretty_err: Option<String>,
    desc_in: TextInputState,
    desc_focused: bool,
    has_devmgr: bool,
    restore_st: Option<Value>,
    prot_rows: Vec<ProtRow>,
    prot_tbl: TableState,
    remote_st: RemoteState,
    hovered_tab: Option<usize>,
    hovered_id: Option<&'static str>,
    restart_needed: bool,
}

impl AppState {
    fn load(initial_tab: usize) -> Self {
        let cfg = config::read(&settings_path());
        let theme_setting = cfg
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow")
            .to_string();
        let import_all = cfg
            .get("import_all")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let gate = sysbus::gate();
        let helper_installed = HelperClient.installed();
        let info = sysinfo::computer();
        let (pretty0, pretty_err) = sysinfo::pretty();
        let mut desc_in = TextInputState::new(&pretty0, 64);
        desc_in.enabled = gate.is_none() && pretty_err.is_none();

        let restore_st = sysinfo::restore_status();
        let mut prot_rows = Vec::new();
        if let Some(ref rst) = restore_st {
            prot_rows.push(ProtRow::Restore(rst.clone()));
        }
        for b in sysinfo::backup_rows() {
            prot_rows.push(ProtRow::Backup(b));
        }
        let prot_tbl = TableState {
            selected: if prot_rows.is_empty() { None } else { Some(0) },
            ..TableState::default()
        };
        let remote_st = sysinfo::remote();

        Self {
            active_tab: initial_tab.min(TABS.len() - 1),
            theme_setting,
            import_all,
            gate,
            helper_installed,
            info,
            pretty0,
            pretty_err,
            desc_in,
            desc_focused: false,
            has_devmgr: sysinfo::tool("nfua-devmgr").is_some(),
            restore_st,
            prot_rows,
            prot_tbl,
            remote_st,
            hovered_tab: None,
            hovered_id: None,
            restart_needed: false,
        }
    }

    fn refresh_name(&mut self) {
        self.info = sysinfo::computer();
        let (p, err) = sysinfo::pretty();
        self.pretty0 = p.clone();
        self.pretty_err = err;
        self.desc_in.set_text(p);
        self.desc_in.enabled = self.gate.is_none() && self.pretty_err.is_none();
    }

    fn refresh_protection(&mut self) {
        self.restore_st = sysinfo::restore_status();
        self.prot_rows.clear();
        if let Some(ref rst) = self.restore_st {
            self.prot_rows.push(ProtRow::Restore(rst.clone()));
        }
        for b in sysinfo::backup_rows() {
            self.prot_rows.push(ProtRow::Backup(b));
        }
        if self.prot_rows.is_empty() {
            self.prot_tbl.selected = None;
        } else {
            self.prot_tbl.selected = Some(self.prot_tbl.selected.unwrap_or(0).min(self.prot_rows.len() - 1));
        }
    }

    fn refresh_remote(&mut self) {
        self.remote_st = sysinfo::remote();
    }

    fn desc_changed(&self) -> bool {
        self.desc_in.enabled && self.desc_in.text.trim() != self.pretty0
    }

    fn restore_enabled(&self, create: bool) -> bool {
        let Some(ref st) = self.restore_st else {
            return false;
        };
        if st.get("error").is_some() || !sysinfo::restore_helper_ok(st) {
            return false;
        }
        if create {
            if self.gate.is_some() {
                return false;
            }
            if st.get("running").and_then(Value::as_bool).unwrap_or(false) {
                return false;
            }
            if !st.get("protection").and_then(Value::as_bool).unwrap_or(false) {
                return false;
            }
        }
        true
    }

    fn status_json(&self, cache: &ThemeCache) -> Map<String, Value> {
        let mode = effective_mode(&self.theme_setting, cache);
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("tab".into(), json!(TABS[self.active_tab]));
        m.insert("dialogs".into(), json!([]));
        m.insert("gate".into(), json!(self.gate));
        m.insert("changes_allowed".into(), json!(self.gate.is_none()));
        m.insert("helper_installed".into(), json!(self.helper_installed));
        m.insert("helper_current".into(), json!(sysbus::helper_copy_exists().map(|_| true)));
        m.insert("import_all".into(), json!(self.import_all));
        m.insert("theme".into(), json!(mode.as_str()));
        m.insert("theme_which".into(), json!("apps"));
        m.insert("theme_setting".into(), json!(self.theme_setting));
        m
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_main(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &AppState,
    w: i32,
    h: i32,
    scale: f32,
    pal: &Palette,
    hits: &mut MainHits,
) {
    *hits = MainHits::default();
    surf.clear(pal.dialog);

    let pad = spx(7, scale);
    let strip_h = spx(38, scale);
    let (tab_rects, pane) = draw_tab_widget(
        surf,
        text,
        pad,
        pad,
        w - pad * 2,
        h - pad - strip_h,
        &TAB_TITLES,
        state.active_tab,
        state.hovered_tab,
        scale,
        pal,
    );
    hits.tabs = tab_rects;

    let bh = spx(24, scale);
    match state.active_tab {
        0 => {
            // ---- Computer Name ----
            let mx = spx(12, scale);
            let my = spx(14, scale);
            let x = pane.x + mx;
            let pw = pane.w - mx * 2;
            let mut cy = pane.y + my;

            let isz = spx(32, scale);
            palette::draw_monitor_icon(surf, x, cy, isz, pal, false);
            let intro_h = draw_wrapped_text(
                surf,
                text,
                x + isz + spx(12, scale),
                cy,
                pw - isz - spx(12, scale),
                "NFUA OS uses the following information to identify your computer on the network.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += isz.max(intro_h) + spx(14, scale);

            let lbl_w = spx(122, scale);
            let val_x = x + lbl_w + spx(10, scale);
            let val_w = pw - lbl_w - spx(10, scale);
            let (asc, desc, lh) = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiRegular);
            let fld_h = spx(24, scale);

            surf.draw_text(
                text,
                x,
                cy + (fld_h - (asc + desc)) / 2 + asc,
                val_x - spx(4, scale),
                "Computer description:",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.desc_input = Rect::new(val_x, cy, val_w, fld_h);
            draw_text_input(
                surf,
                text,
                hits.desc_input,
                &state.desc_in,
                state.desc_focused,
                state.hovered_id == Some("desc"),
                scale,
                pal,
            );
            cy += fld_h + spx(6, scale);

            let ex_h = draw_wrapped_text(
                surf,
                text,
                val_x,
                cy,
                val_w,
                "For example: \"Kitchen Computer\" or \"Mary's Computer\".",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            cy += ex_h + spx(8, scale);

            let full_str = if !state.info.kernel_name.is_empty() {
                state.info.kernel_name.as_str()
            } else {
                state.info.static_name.as_str()
            };
            surf.draw_text(text, x, cy + asc, val_x - spx(4, scale), "Full computer name:", UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            surf.draw_text(text, val_x, cy + asc, x + pw, full_str, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            hits.full_name = Rect::new(val_x, cy, val_w, lh + spx(4, scale));
            cy += lh + spx(8, scale);

            let wg_str = state
                .info
                .workgroup
                .as_deref()
                .unwrap_or("WORKGROUP (Samba is not set up)");
            surf.draw_text(text, x, cy + asc, val_x - spx(4, scale), "Workgroup:", UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            surf.draw_text(text, val_x, cy + asc, x + pw, wg_str, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            hits.workgroup = Rect::new(val_x, cy, val_w, lh + spx(4, scale));
            cy += lh + spx(18, scale);

            let bw = spx(90, scale);
            let txt_w = pw - bw - spx(10, scale);
            let h1 = draw_wrapped_text(
                surf,
                text,
                x,
                cy,
                txt_w,
                "To use a wizard to join a domain or workgroup, click Network ID.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let row1_h = h1.max(bh);
            hits.btn_netid = Rect::new(x + pw - bw, cy + row1_h - bh, bw, bh);
            draw_button(surf, text, icons, hits.btn_netid, "Network ID...", scale, pal, false, false, false, false, false);
            cy += row1_h + spx(12, scale);

            let h2 = draw_wrapped_text(
                surf,
                text,
                x,
                cy,
                txt_w,
                "To rename this computer or change its domain or workgroup, click Change.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let row2_h = h2.max(bh);
            let change_en = state.gate.is_none() && state.helper_installed;
            hits.btn_change = Rect::new(x + pw - bw, cy + row2_h - bh, bw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_change,
                "Change...",
                scale,
                pal,
                change_en,
                false,
                state.hovered_id == Some("change"),
                false,
                true,
            );

            // Pending restart notice or tidy link near bottom of pane
            let mut bot_y = pane.y + pane.h - spx(12, scale);
            if state.info.tidy {
                let lbl = format!("Remove the old name {} from /etc/hosts", state.info.old_name);
                let lh_link = spx(20, scale);
                bot_y -= lh_link;
                hits.link_tidy = draw_link_button(
                    surf,
                    text,
                    icons,
                    x,
                    bot_y,
                    pw,
                    &lbl,
                    scale,
                    pal,
                    change_en,
                    state.hovered_id == Some("tidy"),
                    true,
                );
                bot_y -= spx(6, scale);
            }
            if state.info.pending {
                let ptxt = format!(
                    "Changes will take effect after you restart this computer. The new name is {}.",
                    state.info.static_name
                );
                let ph = spx(34, scale);
                bot_y -= ph;
                palette::draw_warning_icon(surf, x, bot_y, spx(16, scale));
                draw_wrapped_text(
                    surf,
                    text,
                    x + spx(24, scale),
                    bot_y,
                    pw - spx(24, scale),
                    &ptxt,
                    UI_FONT_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
        1 => {
            // ---- Hardware ----
            let m = spx(10, scale);
            let x = pane.x + m;
            let pw = pane.w - m * 2;
            let cy = pane.y + m;
            let gh = spx(118, scale);
            draw_group_box(surf, text, Rect::new(x, cy, pw, gh), "Device Manager", pal.page, scale, pal, true);
            let gx = x + spx(10, scale);
            let giw = pw - spx(20, scale);
            let gy = cy + spx(20, scale);
            let isz = spx(32, scale);
            palette::draw_devmgr_icon(surf, gx, gy, isz);
            draw_wrapped_text(
                surf,
                text,
                gx + isz + spx(10, scale),
                gy,
                giw - isz - spx(10, scale),
                "The Device Manager lists all the hardware devices installed on your computer. Use the Device Manager to change the properties of any device.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let bw = spx(112, scale);
            hits.btn_devmgr = Rect::new(gx + giw - bw, cy + gh - spx(10, scale) - bh, bw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_devmgr,
                "Device Manager",
                scale,
                pal,
                state.has_devmgr,
                false,
                state.hovered_id == Some("devmgr"),
                false,
                false,
            );
        }
        2 => {
            // ---- Advanced ----
            let m = spx(10, scale);
            let x = pane.x + m;
            let pw = pane.w - m * 2;
            let mut cy = pane.y + m;
            cy += draw_wrapped_text(
                surf,
                text,
                x,
                cy,
                pw,
                "You must be logged on as an Administrator to make most of these changes.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += spx(10, scale);
            let specs: &[(&str, &str, &str, i32)] = &[
                ("perf", "Performance", "Visual effects, processor scheduling, memory usage, and virtual memory", 96),
                ("profiles", "User Profiles", "Desktop settings related to your sign-in", 82),
                ("startup", "Startup and Recovery", "System startup, system failure, and debugging information", 82),
            ];
            let bw = spx(75, scale);
            for &(key, title, desc, h_log) in specs {
                let gh = spx(h_log, scale);
                let gr = Rect::new(x, cy, pw, gh);
                draw_group_box(surf, text, gr, title, pal.page, scale, pal, true);
                let gx = gr.x + spx(10, scale);
                let giw = gr.w - spx(20, scale);
                draw_wrapped_text(surf, text, gx, gr.y + spx(20, scale), giw, desc, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
                let br = Rect::new(gx + giw - bw, gr.y + gr.h - spx(10, scale) - bh, bw, bh);
                draw_button(surf, text, icons, br, "Settings...", scale, pal, true, false, state.hovered_id == Some(key), false, false);
                match key {
                    "perf" => hits.btn_perf = br,
                    "profiles" => hits.btn_profiles = br,
                    _ => hits.btn_startup = br,
                }
                cy += gh + spx(8, scale);
            }
            let env_w = spx(150, scale);
            hits.btn_env = Rect::new(x + pw - env_w, cy + spx(2, scale), env_w, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_env,
                "Environment Variables...",
                scale,
                pal,
                true,
                false,
                state.hovered_id == Some("env"),
                false,
                false,
            );
        }
        3 => {
            // ---- System Protection ----
            let m = spx(10, scale);
            let x = pane.x + m;
            let pw = pane.w - m * 2;
            let mut cy = pane.y + spx(12, scale);
            let isz = spx(32, scale);
            palette::draw_drive_icon(surf, x, cy, isz);
            let th = draw_wrapped_text(
                surf,
                text,
                x + isz + spx(12, scale),
                cy + spx(6, scale),
                pw - isz - spx(12, scale),
                "Use system protection to undo unwanted system changes.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += isz.max(th) + spx(10, scale);

            let g1_h = spx(82, scale);
            draw_group_box(surf, text, Rect::new(x, cy, pw, g1_h), "System Restore", pal.page, scale, pal, true);
            let gx = x + spx(10, scale);
            let giw = pw - spx(20, scale);
            let rbw = spx(112, scale);
            draw_wrapped_text(
                surf,
                text,
                gx,
                cy + spx(20, scale),
                giw - rbw - spx(10, scale),
                "You can undo system changes by reverting your computer to a previous restore point.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.btn_restore = Rect::new(gx + giw - rbw, cy + g1_h - spx(12, scale) - bh, rbw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_restore,
                "System Restore...",
                scale,
                pal,
                state.restore_enabled(false),
                false,
                state.hovered_id == Some("restore"),
                false,
                false,
            );
            cy += g1_h + spx(8, scale);

            let g2_h = (pane.y + pane.h - cy - m).max(spx(210, scale));
            draw_group_box(surf, text, Rect::new(x, cy, pw, g2_h), "Protection Settings", pal.page, scale, pal, true);
            let mut y2 = cy + spx(18, scale);
            hits.backups_table = Rect::new(gx, y2, giw, spx(76, scale));
            let trows: Vec<TableRowData> = state
                .prot_rows
                .iter()
                .map(|r| match r {
                    ProtRow::Restore(st) => TableRowData {
                        cells: vec![sysinfo::RESTORE_ROW_TITLE.into(), sysinfo::restore_state_text(st)],
                        disabled: false,
                        icon: Some("drive"),
                    },
                    ProtRow::Backup(b) => {
                        let st_txt = if b.running {
                            "Running"
                        } else {
                            match b.on {
                                Some(true) => "On",
                                Some(false) => "Off",
                                None => "Unknown",
                            }
                        };
                        TableRowData {
                            cells: vec![b.title.clone(), st_txt.into()],
                            disabled: false,
                            icon: Some(if b.icon == "cloud" { "cloud" } else { "drive" }),
                        }
                    }
                })
                .collect();
            draw_table(surf, text, hits.backups_table, &["Available Drives and Backups", "Protection"], &[245, 90], &trows, &state.prot_tbl, scale, pal);
            y2 += hits.backups_table.h + spx(8, scale);

            let sel = state.prot_tbl.selected.and_then(|i| state.prot_rows.get(i));
            let (detail_txt, cfg_txt, cre_txt, cfg_en, cre_en, cre_shield) = match sel {
                Some(ProtRow::Restore(st)) => (
                    sysinfo::restore_detail(st),
                    "Change restore settings, manage disk space, and delete restore points.",
                    "Create a restore point right now for the system disk.",
                    state.restore_enabled(false),
                    state.restore_enabled(true),
                    true,
                ),
                Some(ProtRow::Backup(b)) => {
                    let det = if let Some(ref e) = b.error {
                        format!("Not readable: {e}")
                    } else {
                        let last = b
                            .last_start
                            .or(b.last_trigger)
                            .map(sysinfo::format_timestamp)
                            .unwrap_or_else(|| "never".into());
                        let next = b
                            .next
                            .map(sysinfo::format_timestamp)
                            .unwrap_or_else(|| "never".into());
                        let res = match b.result.as_deref() {
                            Some("success") => " (succeeded)".to_string(),
                            Some(s) if !s.is_empty() => format!(" ({s})"),
                            _ => String::new(),
                        };
                        format!("Last run: {last}{res}.  Next run: {next}.")
                    };
                    let cen = state.gate.is_none() && b.installed != Some(false) && !b.running;
                    (
                        det,
                        "See what the selected backup keeps, where, and how to restore from it.",
                        "Run the selected backup right now.",
                        true,
                        cen,
                        !b.user,
                    )
                }
                None => (
                    format!(
                        "No backups are listed. Add your backup timers to {}.",
                        sysinfo::backups_file().display()
                    ),
                    "See what the selected backup keeps, where, and how to restore from it.",
                    "Run the selected backup right now.",
                    false,
                    false,
                    true,
                ),
            };

            let dh = draw_wrapped_text(surf, text, gx, y2, giw, &detail_txt, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text_dim);
            y2 += dh.min(spx(34, scale)) + spx(8, scale);

            let bw90 = spx(90, scale);
            let tw = giw - bw90 - spx(8, scale);
            let h_cfg = draw_wrapped_text(surf, text, gx, y2, tw, cfg_txt, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            let r_cfg_h = h_cfg.max(bh);
            hits.btn_configure = Rect::new(gx + giw - bw90, y2 + r_cfg_h - bh, bw90, bh);
            draw_button(surf, text, icons, hits.btn_configure, "Configure...", scale, pal, cfg_en, false, state.hovered_id == Some("cfg"), false, false);
            y2 += r_cfg_h + spx(8, scale);

            let h_cre = draw_wrapped_text(surf, text, gx, y2, tw, cre_txt, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            let r_cre_h = h_cre.max(bh);
            hits.btn_create = Rect::new(gx + giw - bw90, y2 + r_cre_h - bh, bw90, bh);
            draw_button(surf, text, icons, hits.btn_create, "Create...", scale, pal, cre_en, false, state.hovered_id == Some("cre"), false, cre_shield);
        }
        _ => {
            // ---- Remote (Dec 1 Sunshine + Moonlight + SSH/xrdp 1:1) ----
            let m = spx(10, scale);
            let x = pane.x + m;
            let pw = pane.w - m * 2;
            let mut cy = pane.y + m;

            let sun = &state.remote_st.sunshine;
            let tools = &state.remote_st.tools;
            let g1_h = if sun.installed { spx(146, scale) } else { spx(126, scale) };
            draw_group_box(surf, text, Rect::new(x, cy, pw, g1_h), "Game & Desktop Streaming Host (Sunshine)", pal.page, scale, pal, true);
            let gx = x + spx(10, scale);
            let giw = pw - spx(20, scale);
            let mut y1 = cy + spx(20, scale);
            let isz = spx(32, scale);
            palette::draw_monitor_icon(surf, gx, y1, isz, pal, true);
            let tx = gx + isz + spx(10, scale);
            let tw = giw - isz - spx(10, scale);
            let mut ty = y1;
            ty += draw_wrapped_text(
                surf,
                text,
                tx,
                ty,
                tw,
                "Stream your desktop and games over your local network with hardware encoding.",
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            ty += spx(4, scale);
            let sun_st = if !sun.installed {
                "Status: Not installed".to_string()
            } else {
                let src = match sun.source.as_deref() {
                    Some("flatpak") => " (Flatpak)",
                    Some("native") => " (system)",
                    Some("unit") => " (user service)",
                    _ => "",
                };
                format!("Status: {}{src}", if sun.running { "Running" } else { "Stopped" })
            };
            ty += draw_wrapped_text(surf, text, tx, ty, tw, &sun_st, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            y1 = (y1 + isz).max(ty) + spx(8, scale);

            if !sun.installed {
                let ibw = spx(130, scale);
                let h_miss = draw_wrapped_text(
                    surf,
                    text,
                    gx,
                    y1,
                    giw - ibw - spx(8, scale),
                    "Not installed. No streaming ports are open by default.",
                    UI_FONT_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                let rh = h_miss.max(bh);
                hits.btn_sun_install = Rect::new(gx + giw - ibw, y1 + rh - bh, ibw, bh);
                draw_button(surf, text, icons, hits.btn_sun_install, "Install Sunshine...", scale, pal, tools.installer, false, state.hovered_id == Some("sun_inst"), false, false);
            } else {
                let tbw = spx(115, scale);
                let en = state.gate.is_none();
                hits.chk_sun_auto = draw_checkbox(surf, text, gx, y1 + spx(3, scale), giw - tbw - spx(8, scale), "Start at login", sun.autostart, en, state.hovered_id == Some("sun_auto"), scale, pal);
                hits.btn_sun_toggle = Rect::new(gx + giw - tbw, y1, tbw, bh);
                let tlbl = if sun.running { "Stop Sunshine" } else { "Start Sunshine" };
                draw_button(surf, text, icons, hits.btn_sun_toggle, tlbl, scale, pal, en, false, state.hovered_id == Some("sun_tog"), false, false);
                y1 += bh + spx(8, scale);
                let wbw = spx(155, scale);
                let fbw = spx(130, scale);
                hits.btn_sun_webui = Rect::new(gx, y1, wbw, bh);
                hits.btn_sun_fw = Rect::new(gx + giw - fbw, y1, fbw, bh);
                draw_button(surf, text, icons, hits.btn_sun_webui, "Open Pairing Web UI...", scale, pal, tools.xdg_open, false, state.hovered_id == Some("sun_web"), false, false);
                draw_button(surf, text, icons, hits.btn_sun_fw, "Private Firewall...", scale, pal, tools.firewall, false, state.hovered_id == Some("sun_fw"), false, false);
            }

            cy += g1_h + spx(8, scale);
            let g2_h = spx(88, scale);
            draw_group_box(surf, text, Rect::new(x, cy, pw, g2_h), "Connect to Another PC (Moonlight)", pal.page, scale, pal, true);
            let moon = &state.remote_st.moonlight;
            let mbw = spx(130, scale);
            let (m_txt, m_btn_lbl, m_en) = if moon.installed {
                let src = match moon.source.as_deref() {
                    Some("flatpak") => " (Flatpak)",
                    Some("native") => " (system)",
                    _ => "",
                };
                (
                    format!("Connect to another PC running Sunshine or a compatible host.\nStatus: Installed{src}"),
                    "Open Moonlight",
                    moon.launch_argv.is_some(),
                )
            } else {
                (
                    "Connect to another PC running Sunshine or a compatible host.\nStatus: Not installed".into(),
                    "Install Moonlight...",
                    tools.installer,
                )
            };
            draw_wrapped_text(surf, text, gx, cy + spx(20, scale), giw - mbw - spx(8, scale), &m_txt, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            hits.btn_moonlight = Rect::new(gx + giw - mbw, cy + g2_h - spx(12, scale) - bh, mbw, bh);
            draw_button(surf, text, icons, hits.btn_moonlight, m_btn_lbl, scale, pal, m_en, false, state.hovered_id == Some("moon"), false, false);

            cy += g2_h + spx(8, scale);
            let g3_h = spx(78, scale);
            draw_group_box(surf, text, Rect::new(x, cy, pw, g3_h), "Remote Desktop & SSH", pal.page, scale, pal, true);
            let ssh_w = match state.remote_st.ssh.state.as_str() {
                "running" => "Running",
                "listening" => "Listening (socket)",
                "stopped" => "Stopped",
                _ => "Not installed",
            };
            let xrdp_w = match state.remote_st.xrdp.state.as_str() {
                "running" => "Running",
                "stopped" => "Stopped",
                _ => "Not installed",
            };
            let sbw = spx(95, scale);
            draw_wrapped_text(
                surf,
                text,
                gx,
                cy + spx(22, scale),
                giw - sbw - spx(8, scale),
                &format!("OpenSSH server: {ssh_w}\nxrdp: {xrdp_w}"),
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let svc_en = (state.remote_st.ssh.installed || state.remote_st.xrdp.installed) && tools.services;
            hits.btn_rem_services = Rect::new(gx + giw - sbw, cy + g3_h - spx(12, scale) - bh, sbw, bh);
            draw_button(surf, text, icons, hits.btn_rem_services, "Services...", scale, pal, svc_en, false, state.hovered_id == Some("rem_svc"), false, false);
        }
    }

    // ---- Bottom button strip (OK / Cancel / Apply) ----
    let bw = spx(75, scale);
    let gap = spx(6, scale);
    let by = h - spx(7, scale) - bh;
    hits.btn_apply = Rect::new(w - pad - bw, by, bw, bh);
    hits.btn_cancel = Rect::new(hits.btn_apply.x - gap - bw, by, bw, bh);
    hits.btn_ok = Rect::new(hits.btn_cancel.x - gap - bw, by, bw, bh);

    draw_button(surf, text, icons, hits.btn_ok, "OK", scale, pal, true, true, state.hovered_id == Some("ok"), false, false);
    draw_button(surf, text, icons, hits.btn_cancel, "Cancel", scale, pal, true, false, state.hovered_id == Some("cancel"), false, false);
    draw_button(surf, text, icons, hits.btn_apply, "Apply", scale, pal, state.desc_changed(), false, state.hovered_id == Some("apply"), false, false);
}

fn root_pos(conn: &RustConnection, win: Window, lx: i32, ly: i32) -> (i32, i32) {
    let root = conn.setup().roots[0].root;
    if let Ok(c) = conn.translate_coordinates(win, root, lx as i16, ly as i16) {
        if let Ok(r) = c.reply() {
            return (r.dst_x as i32, r.dst_y as i32);
        }
    }
    (lx, ly)
}

pub fn run_gui(
    target: LaunchTarget,
    mut server: Option<&mut LineServer>,
    shot_path: Option<&Path>,
) -> Result<i32, String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let depth = conn.setup().roots[screen_num].root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);

    let mut theme_cache = ThemeCache::new();
    let cfg_init = config::read(&settings_path());
    let theme_pref = cfg_init.get("theme").and_then(Value::as_str).unwrap_or("follow");
    let mode = effective_mode(theme_pref, &theme_cache);
    let pal = Palette::for_mode(mode, &theme_cache.snapshot().accent);

    let mut text = TextEngine::new(None).ok_or_else(|| "TextEngine init failed".to_string())?;
    text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
    let mut icons = IconLoader::new();
    let mut clip = ClipboardManager::new(&conn).map_err(|e| format!("clipboard: {e}"))?;
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let keys = PhysicalKeys::from_connection(&conn);
    crate::keymap::init(&conn);
    let geom_store = WindowGeomStore::for_app("sysprop").unwrap_or_else(|_| {
        WindowGeomStore::from_path(settings_path().with_file_name("windows.json"))
    });

    // Standalone sub-dialog direct launch (--env / --startup / --performance / --profiles)
    if let LaunchTarget::Dialog(ref kind) = target {
        let import_all = cfg_init.get("import_all").and_then(Value::as_bool).unwrap_or(true);
        let mut ctx = UiCtx {
            conn: &conn,
            screen_num,
            depth,
            scale,
            text: &mut text,
            icons: &mut icons,
            clip: &mut clip,
            cursors: &mut cursors,
            keys: &keys,
            pal,
            geom_store: &geom_store,
        };
        let mut noop = |_: &RustConnection| {};
        match kind.as_str() {
            "env" => show_env_vars_dialog(&mut ctx, None, import_all, shot_path, &mut noop),
            "startup" => show_startup_dialog(&mut ctx, None, shot_path, &mut noop),
            "performance" => show_performance_dialog(&mut ctx, None, shot_path, &mut noop),
            "profiles" => show_profiles_dialog(&mut ctx, None, shot_path, &mut noop),
            _ => return Err(format!("unknown dialog: {kind}")),
        }
        cursors.release(&conn);
        return Ok(0);
    }

    let initial_tab = match target {
        LaunchTarget::Tab(i) => i,
        LaunchTarget::Dialog(_) => 0,
    };

    let phys_w = spx(420, scale) as u32;
    let phys_h = spx(486, scale) as u32;
    let saved = geom_store.load("main", scale);
    let (dx, dy) = if let Some(g) = saved {
        (g.x, g.y)
    } else {
        let scr = &conn.setup().roots[screen_num];
        (
            (scr.width_in_pixels as i32 - phys_w as i32) / 2,
            (scr.height_in_pixels as i32 - phys_h as i32) / 2,
        )
    };
    let (x, y, w, h) = window_geom::clamp_to_workarea(&conn, screen_num, dx, dy, phys_w, phys_h, phys_w, phys_h);

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let created = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        x,
        y,
        w,
        h,
        w,
        h,
        Some((w, h)),
        mask,
    )?;
    window_geom::set_window_title(&conn, created.window, "System Properties");
    window_geom::set_wm_class(&conn, created.window, "nfua-sysprop", "nfua-sysprop");

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, w, h);

    let mut state = AppState::load(initial_tab);
    let mut hits = MainHits::default();
    let mut pal = Palette::for_mode(
        effective_mode(&state.theme_setting, &theme_cache),
        &theme_cache.snapshot().accent,
    );

    // Paint BEFORE mapping (zero-flash rule!)
    paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
    if let Some(sp) = shot_path {
        surf.save_png(sp)?;
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.free_gc(created.gc);
        let _ = conn.destroy_window(created.window);
        return Ok(0);
    }

    let _ = conn.map_window(created.window);
    let _ = surf.present(&conn, created.window, created.gc, depth);
    let _ = conn.flush();

    let mut running = true;
    let x11_fd = conn.stream().as_raw_fd();
    let ipc_fd = server.as_deref().map(|s| s.listener_fd()).unwrap_or(-1);
    let keys_spec = app_keys();
    // inotify on theme.json / fonts.json replaces the old 120 ms stat polling: zero idle wakeups.
    let mut watcher = FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok();
    let watch_fd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let sig_wake = crate::idle::SignalWake::install();
    let sig_fd = sig_wake.as_ref().map(|s| s.fd()).unwrap_or(-1);
    // An event x11rb already read into its own buffer (during a reply) leaves the socket empty:
    // pick it up before sleeping, or poll(2) would wait for the next unrelated X event.
    let mut stashed: Option<Event> = None;

    while running {
        if stashed.is_none() {
            match conn.poll_for_event() {
                Ok(ev) => stashed = ev,
                Err(_) => break, // X server gone: never spin on a hung-up socket
            }
        }
        let timeout = crate::idle::loop_poll_ms(stashed.is_some(), watcher.is_some());
        let mut fds = [x11_fd, ipc_fd, watch_fd, sig_fd]
            .into_iter()
            .filter(|fd| *fd >= 0)
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect::<Vec<_>>();
        if let Some(sw) = sig_wake.as_ref() {
            sw.set_polling(true);
        }
        // SAFETY: `fds` is a valid, initialised pollfd array of the given length.
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout);
        }
        if let Some(sw) = sig_wake.as_ref() {
            sw.set_polling(false);
            if sw.drain() {
                break;
            }
        }

        // Handle IPC commands
        if let Some(srv) = server.as_deref_mut() {
            let mut open_dialog_req: Option<String> = None;
            let mut ipc_dirty = false;
            let _ = srv.poll_once(|line, _pid| {
                let mut cur_settings = Map::new();
                cur_settings.insert("theme".into(), json!(state.theme_setting));
                cur_settings.insert("import_all".into(), json!(state.import_all));
                let cur_status = state.status_json(&theme_cache);
                let applied: std::cell::RefCell<Vec<(String, Value)>> = std::cell::RefCell::new(Vec::new());
                let hook_reply = cli::serve_hook(
                    line,
                    &keys_spec,
                    || {
                        let mut m = cur_settings.clone();
                        for (k, v) in applied.borrow().iter() {
                            m.insert(k.clone(), v.clone());
                        }
                        m
                    },
                    |k, v| {
                        let mut ch = Map::new();
                        ch.insert(k.to_string(), v.clone());
                        let _ = config::merge_write(&settings_path(), &ch, &[], true);
                        applied.borrow_mut().push((k.to_string(), v));
                        Ok(())
                    },
                    || cur_status.clone(),
                );
                for (k, v) in applied.into_inner() {
                    if k == "theme" {
                        if let Some(s) = v.as_str() {
                            state.theme_setting = s.to_string();
                            pal = Palette::for_mode(
                                effective_mode(&state.theme_setting, &theme_cache),
                                &theme_cache.snapshot().accent,
                            );
                            ipc_dirty = true;
                        }
                    } else if k == "import_all" {
                        if let Some(b) = v.as_bool() {
                            state.import_all = b;
                        }
                    }
                }
                if let Some(r) = hook_reply {
                    return Some(r);
                }
                if line == "SHOW" {
                    window_geom::raise_and_activate(&conn, created.root, created.window);
                    return Some("OK".into());
                }
                if let Some(tab) = line.strip_prefix("TAB\t") {
                    if let Some(idx) = TABS.iter().position(|&t| t == tab) {
                        state.active_tab = idx;
                        if idx == 4 {
                            state.refresh_remote();
                        }
                        ipc_dirty = true;
                    }
                    window_geom::raise_and_activate(&conn, created.root, created.window);
                    return Some("OK".into());
                }
                if let Some(dlg) = line.strip_prefix("OPEN\t") {
                    if matches!(dlg, "env" | "performance" | "startup" | "profiles") {
                        open_dialog_req = Some(dlg.to_string());
                        return Some("OK".into());
                    }
                    return Some(format!("ERR no dialog {dlg}"));
                }
                if line == "PING" {
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".into());
                }
                None
            });
            if ipc_dirty {
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
            }
            if let Some(dk) = open_dialog_req {
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
                let mut ctx = UiCtx {
                    conn: &conn,
                    screen_num,
                    depth,
                    scale,
                    text: &mut text,
                    icons: &mut icons,
                    clip: &mut clip,
                    cursors: &mut cursors,
                    keys: &keys,
                    pal,
                    geom_store: &geom_store,
                };
                let mut repaint_host = |c: &RustConnection| {
                    let _ = surf.present(c, created.window, created.gc, depth);
                };
                match dk.as_str() {
                    "env" => show_env_vars_dialog(&mut ctx, Some(created.window), state.import_all, None, &mut repaint_host),
                    "startup" => show_startup_dialog(&mut ctx, Some(created.window), None, &mut repaint_host),
                    "performance" => show_performance_dialog(&mut ctx, Some(created.window), None, &mut repaint_host),
                    "profiles" => show_profiles_dialog(&mut ctx, Some(created.window), None, &mut repaint_host),
                    _ => {}
                }
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
            }
        }

        // Live theme / font smoothing refresh (on inotify changes, or each pass without inotify)
        let theme_files_changed = match watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => true,
        };
        if theme_files_changed && theme_cache.refresh() {
            text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
            pal = Palette::for_mode(
                effective_mode(&state.theme_setting, &theme_cache),
                &theme_cache.snapshot().accent,
            );
            paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
            let _ = surf.present(&conn, created.window, created.gc, depth);
        }

        // Drain all pending X11 events (coalescing motion!)
        let mut dirty = false;
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let ev = match stashed.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => {
                        running = false;
                        break;
                    }
                },
            };
            crate::keymap::observe(&conn, &ev);
            match ev {
                Event::ClientMessage(cm)
                    if cm.window == created.window
                        && cm.format == 32
                        && cm.data.as_data32()[0] == created.wm_delete_window =>
                {
                    running = false;
                }
                Event::Expose(ex) if ex.window == created.window && ex.count == 0 => {
                    dirty = true;
                }
                Event::MotionNotify(m) if m.event == created.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if state.active_tab == 3 && state.prot_tbl.sb_drag.is_some() {
                        if state.prot_tbl.sb_motion(hits.backups_table, true, state.prot_rows.len(), scale, mx, my) {
                            dirty = true;
                        }
                    } else {
                        last_motion = Some((mx, my));
                    }
                }
                Event::ButtonRelease(br) if br.event == created.window && br.detail == 1 => {
                    if state.prot_tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                        dirty = true;
                    }
                }
                Event::LeaveNotify(lv) if lv.event == created.window => {
                    if state.hovered_tab.is_some() || state.hovered_id.is_some() {
                        state.hovered_tab = None;
                        state.hovered_id = None;
                        cursors.set(&conn, created.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(cl) => {
                    clip.handle_selection_clear(&cl);
                }
                Event::KeyPress(kp) if kp.event == created.window => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let sym = keys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE {
                        running = false;
                    } else if sym == XK_F1 {
                        let mut repaint_host = || {
                            let _ = surf.present(&conn, created.window, created.gc, depth);
                        };
                        dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            created.window,
                            &mut text,
                            scale,
                            pal.light,
                            &AboutInfo {
                                app_name: "System Properties",
                                version: "1.0.0",
                                summary: "Computer Name, Hardware, Advanced, System Protection, and Remote settings.",
                                bullets: &[
                                    "Environment Variables (~/.config/environment.d + /etc/environment via polkit)",
                                    "Startup & Recovery (GRUB menu, os-prober, dual-boot clock sync)",
                                    "Performance Options, Virtual Memory & CPU Security Mitigations",
                                ],
                                shortcuts: &[
                                    ("Ctrl+Tab", "Next tab"),
                                    ("Ctrl+Shift+Tab", "Previous tab"),
                                    ("Esc", "Close"),
                                    ("F1", "About System Properties"),
                                ],
                                footer: "NFUA OS",
                            },
                            &mut repaint_host,
                        );
                        dirty = true;
                    } else if ctrl && sym == XK_TAB {
                        state.active_tab = if shift {
                            (state.active_tab + TABS.len() - 1) % TABS.len()
                        } else {
                            (state.active_tab + 1) % TABS.len()
                        };
                        state.desc_focused = false;
                        if state.active_tab == 4 {
                            state.refresh_remote();
                        }
                        dirty = true;
                    } else if state.active_tab == 0 && state.desc_focused {
                        if sym == XK_RETURN || sym == XK_KP_ENTER {
                            if apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc) {
                                running = false;
                            }
                            dirty = true;
                        } else if state.desc_in.handle_key(&kp, &keys, &mut clip, &conn, created.window) {
                            dirty = true;
                        }
                    } else if sym == XK_LEFT {
                        state.active_tab = (state.active_tab + TABS.len() - 1) % TABS.len();
                        dirty = true;
                    } else if sym == XK_RIGHT {
                        state.active_tab = (state.active_tab + 1) % TABS.len();
                        dirty = true;
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        if apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc) {
                            running = false;
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == created.window => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if state.active_tab == 3 && hits.backups_table.contains(mx, my) {
                            let vis = state.prot_tbl.visible_count(hits.backups_table, true, scale);
                            state.prot_tbl.scroll_by(if dir > 0 { -1 } else { 1 }, state.prot_rows.len(), vis);
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail == 3 {
                        // Right-click context menu!
                        let (rx, ry) = root_pos(&conn, created.window, mx, my);
                        if state.active_tab == 0 && hits.desc_input.contains(mx, my) {
                            state.desc_focused = true;
                            if state.desc_in.show_context_menu(&conn, screen_num, created.window, &mut text, &mut icons, &mut clip, rx, ry, scale, pal.light) {
                                dirty = true;
                            }
                        } else {
                            let cname = if !state.info.kernel_name.is_empty() {
                                state.info.kernel_name.clone()
                            } else {
                                state.info.static_name.clone()
                            };
                            let items = vec![
                                MenuItem::action("copy_name", "Copy computer name").with_enabled(!cname.is_empty()),
                                MenuItem::Separator,
                                MenuItem::action("shortcuts", "Keyboard Shortcuts"),
                                MenuItem::action("about", "About System Properties").with_shortcut("F1"),
                            ];
                            if let Some(pick) = context_menu::show_context_menu_themed(&conn, screen_num, &mut text, &mut icons, &items, rx, ry, scale, None, Some(pal.light)) {
                                let mut repaint_host = || {
                                    let _ = surf.present(&conn, created.window, created.gc, depth);
                                };
                                match pick.as_str() {
                                    "copy_name" => clip.set_text(&conn, created.window, cname),
                                    "shortcuts" => {
                                        dialogs::show_shortcuts_dialog(
                                            &conn,
                                            screen_num,
                                            created.window,
                                            &mut text,
                                            scale,
                                            pal.light,
                                            "Keyboard Shortcuts",
                                            &[(
                                                "Navigation",
                                                &[
                                                    ("Ctrl+Tab", "Next tab"),
                                                    ("Ctrl+Shift+Tab", "Previous tab"),
                                                    ("Left / Right", "Switch tab"),
                                                    ("Enter", "OK / Apply"),
                                                    ("Esc", "Cancel / Close"),
                                                    ("F1", "About System Properties"),
                                                ],
                                            )],
                                            &mut repaint_host,
                                        );
                                    }
                                    "about" => {
                                        dialogs::show_about_dialog(
                                            &conn,
                                            screen_num,
                                            created.window,
                                            &mut text,
                                            scale,
                                            pal.light,
                                            &AboutInfo {
                                                app_name: "System Properties",
                                                version: "1.0.0",
                                                summary: "Computer Name, Hardware, Advanced, System Protection, and Remote settings.",
                                                bullets: &[
                                                    "Environment Variables (~/.config/environment.d + /etc/environment)",
                                                    "Startup & Recovery (GRUB, os-prober, dual-boot clock)",
                                                    "Performance Options, Virtual Memory & CPU Mitigations",
                                                ],
                                                shortcuts: &[("Ctrl+Tab", "Switch tabs"), ("Esc", "Close")],
                                                footer: "NFUA OS",
                                            },
                                            &mut repaint_host,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }

                    // Tab bar clicks
                    if let Some(ti) = hits.tabs.iter().position(|r| r.contains(mx, my)) {
                        if ti != state.active_tab {
                            state.active_tab = ti;
                            state.desc_focused = false;
                            if ti == 4 {
                                state.refresh_remote();
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    // Strip buttons
                    if hits.btn_cancel.contains(mx, my) {
                        running = false;
                        continue;
                    }
                    if hits.btn_ok.contains(mx, my) {
                        if apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc) {
                            running = false;
                        }
                        dirty = true;
                        continue;
                    }
                    if hits.btn_apply.contains(mx, my) && state.desc_changed() {
                        let _ = apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc);
                        dirty = true;
                        continue;
                    }

                    // Tab-specific clicks
                    state.desc_focused = false;
                    let mut ctx = UiCtx {
                        conn: &conn,
                        screen_num,
                        depth,
                        scale,
                        text: &mut text,
                        icons: &mut icons,
                        clip: &mut clip,
                        cursors: &mut cursors,
                        keys: &keys,
                        pal,
                        geom_store: &geom_store,
                    };
                    let mut repaint_host = |c: &RustConnection| {
                        let _ = surf.present(c, created.window, created.gc, depth);
                    };

                    match state.active_tab {
                        0 => {
                            if hits.desc_input.contains(mx, my) && state.desc_in.enabled {
                                state.desc_focused = true;
                                state.desc_in.place_cursor_from_x(mx, hits.desc_input, ctx.text, scale, bp.state.contains(KeyButMask::SHIFT));
                                dirty = true;
                            } else if hits.btn_change.contains(mx, my) && state.gate.is_none() && state.helper_installed {
                                if show_name_changes_dialog(&mut ctx, Some(created.window), &state.info, &mut repaint_host) {
                                    state.restart_needed = true;
                                    state.refresh_name();
                                }
                                dirty = true;
                            } else if state.info.tidy && hits.link_tidy.contains(mx, my) && state.gate.is_none() && state.helper_installed {
                                if let Err(e) = HelperClient.tidy_hosts() {
                                    show_message_dialog(&mut ctx, Some(created.window), "System Properties", &format!("/etc/hosts was not changed.\n\n{}", e.message), None, MsgIcon::Error, &[("ok", "OK")], "ok", &mut repaint_host);
                                }
                                state.refresh_name();
                                dirty = true;
                            }
                        }
                        1 => {
                            if hits.btn_devmgr.contains(mx, my) && state.has_devmgr {
                                if let Some(p) = sysinfo::tool("nfua-devmgr") {
                                    let _ = sysinfo::launch_detached(&p, &[]);
                                }
                            }
                        }
                        2 => {
                            if hits.btn_perf.contains(mx, my) {
                                show_performance_dialog(&mut ctx, Some(created.window), None, &mut repaint_host);
                                dirty = true;
                            } else if hits.btn_profiles.contains(mx, my) {
                                show_profiles_dialog(&mut ctx, Some(created.window), None, &mut repaint_host);
                                dirty = true;
                            } else if hits.btn_startup.contains(mx, my) {
                                show_startup_dialog(&mut ctx, Some(created.window), None, &mut repaint_host);
                                dirty = true;
                            } else if hits.btn_env.contains(mx, my) {
                                show_env_vars_dialog(&mut ctx, Some(created.window), state.import_all, None, &mut repaint_host);
                                dirty = true;
                            }
                        }
                        3 => {
                            if state.prot_tbl.sb_press(hits.backups_table, true, state.prot_rows.len(), scale, mx, my) {
                                dirty = true;
                            } else if hits.backups_table.contains(mx, my) {
                                if let Some(r) = state.prot_tbl.row_at(hits.backups_table, my, true, scale) {
                                    if r < state.prot_rows.len() {
                                        state.prot_tbl.selected = Some(r);
                                        dirty = true;
                                    }
                                }
                            } else if hits.btn_restore.contains(mx, my) && state.restore_enabled(false) {
                                if let Some(p) = sysinfo::tool(sysinfo::RESTORE_NAME) {
                                    let _ = sysinfo::launch_detached(&p, &["--wizard".into()]);
                                }
                            } else if hits.btn_configure.contains(mx, my) {
                                match state.prot_tbl.selected.and_then(|i| state.prot_rows.get(i)).cloned() {
                                    Some(ProtRow::Restore(_)) if state.restore_enabled(false) => {
                                        if let Some(p) = sysinfo::tool(sysinfo::RESTORE_NAME) {
                                            let _ = sysinfo::launch_detached(&p, &["--configure-dialog".into()]);
                                        }
                                    }
                                    Some(ProtRow::Backup(b)) => {
                                        let sz = b.size_path.as_deref().and_then(sysinfo::du_bytes).map(sysinfo::format_size).unwrap_or_else(|| {
                                            if b.size_hint.is_empty() { "not known".into() } else { b.size_hint.clone() }
                                        });
                                        let det = format!(
                                            "What: {}\n\nWhere: {}\n\nRestore: {}\n\nSchedule: {} timer {} ({}). Size: {sz}\n\nTo turn it on or off, use the Task Scheduler.",
                                            b.what,
                                            b.where_str,
                                            b.restore,
                                            if b.user { "user" } else { "system" },
                                            b.timer,
                                            b.enabled.as_deref().unwrap_or("?")
                                        );
                                        show_message_dialog(&mut ctx, Some(created.window), "System Protection", &b.title, Some(&det), MsgIcon::Info, &[("ok", "OK")], "ok", &mut repaint_host);
                                        dirty = true;
                                    }
                                    _ => {}
                                }
                            } else if hits.btn_create.contains(mx, my) {
                                match state.prot_tbl.selected.and_then(|i| state.prot_rows.get(i)).cloned() {
                                    Some(ProtRow::Restore(_)) if state.restore_enabled(true) => {
                                        if let Some(p) = sysinfo::tool(sysinfo::RESTORE_NAME) {
                                            let _ = sysinfo::launch_detached(&p, &["--create-dialog".into()]);
                                        }
                                    }
                                    Some(ProtRow::Backup(b)) if state.gate.is_none() && b.installed != Some(false) && !b.running => {
                                        let go = if !b.user {
                                            show_red_warning_dialog(
                                                &mut ctx,
                                                Some(created.window),
                                                "System Protection",
                                                &format!("Run the backup \"{}\" now?", b.title),
                                                if b.run_note.is_empty() { "It runs the backup's system unit now." } else { &b.run_note },
                                                &[format!("It runs as the system unit {}; you are asked for your password.", b.service)],
                                                None,
                                                None,
                                                "Run now",
                                                &mut repaint_host,
                                            )
                                        } else {
                                            true
                                        };
                                        if go {
                                            if let Err(e) = SystemdClient::new(b.user).start(&b.service) {
                                                show_message_dialog(&mut ctx, Some(created.window), "System Protection", &format!("The backup did not start.\n\n{}", e.message), None, MsgIcon::Error, &[("ok", "OK")], "ok", &mut repaint_host);
                                            }
                                            state.refresh_protection();
                                        }
                                        dirty = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {
                            // Remote tab clicks
                            let sun = state.remote_st.sunshine.clone();
                            let moon = state.remote_st.moonlight.clone();
                            let tools = state.remote_st.tools.clone();
                            if !sun.installed && hits.btn_sun_install.contains(mx, my) && tools.installer {
                                if let Some(p) = sysinfo::tool("nfua-install") {
                                    let _ = sysinfo::launch_detached(&p, &["--page".into(), "browse".into(), "--entry".into(), "sunshine".into()]);
                                }
                            } else if sun.installed && state.gate.is_none() && hits.chk_sun_auto.contains(mx, my) {
                                let want = !sun.autostart;
                                let res = if sun.autostart_mode.as_deref() == Some("systemd") {
                                    let sd = SystemdClient::new(true);
                                    if want { sd.enable(&sun.unit) } else { sd.disable(&sun.unit) }.map_err(|e| e.message)
                                } else {
                                    let exec = if sun.flatpak {
                                        format!("flatpak run {}", sysinfo::SUNSHINE_FLATPAK)
                                    } else {
                                        sun.binary.as_deref().map(sysinfo::desktop_exec_arg).unwrap_or_else(|| "sunshine".into())
                                    };
                                    sysinfo::set_sunshine_autostart_desktop(want, &exec)
                                };
                                if let Err(msg) = res {
                                    show_message_dialog(&mut ctx, Some(created.window), "System Properties", &format!("Could not change Sunshine startup setting.\n\n{msg}"), None, MsgIcon::Error, &[("ok", "OK")], "ok", &mut repaint_host);
                                }
                                state.refresh_remote();
                                dirty = true;
                            } else if sun.installed && state.gate.is_none() && hits.btn_sun_toggle.contains(mx, my) {
                                let sd = SystemdClient::new(true);
                                let res = if sun.running {
                                    if sun.unit_loaded {
                                        sd.stop(&sun.unit).map_err(|e| e.message)
                                    } else if sun.flatpak {
                                        if let Some(fp) = sysinfo::tool("flatpak") {
                                            let _ = sysinfo::run_cmd(&fp, &["kill", sysinfo::SUNSHINE_FLATPAK]);
                                        }
                                        Ok(())
                                    } else {
                                        Ok(())
                                    }
                                } else if sun.unit_loaded {
                                    sd.start(&sun.unit).map_err(|e| e.message)
                                } else if let Some(ref argv) = sun.launch_argv {
                                    sysinfo::launch_detached(Path::new(&argv[0]), &argv[1..])
                                } else {
                                    Err("No command found to start Sunshine.".into())
                                };
                                if let Err(msg) = res {
                                    show_message_dialog(&mut ctx, Some(created.window), "System Properties", &format!("Could not toggle Sunshine.\n\n{msg}"), None, MsgIcon::Error, &[("ok", "OK")], "ok", &mut repaint_host);
                                }
                                state.refresh_remote();
                                dirty = true;
                            } else if sun.installed && hits.btn_sun_webui.contains(mx, my) && tools.xdg_open {
                                if let Some(p) = sysinfo::tool("xdg-open") {
                                    let _ = sysinfo::launch_detached(&p, &[sysinfo::SUNSHINE_WEBUI_URL.into()]);
                                }
                            } else if sun.installed && hits.btn_sun_fw.contains(mx, my) && tools.firewall {
                                if let Some(p) = sysinfo::tool("nfua-firewall") {
                                    let _ = sysinfo::launch_detached(&p, &["--page".into(), "apps".into(), "--allow-port".into(), sysinfo::SUNSHINE_FIREWALL_PORTS.into(), "--name".into(), "Sunshine".into()]);
                                }
                            } else if hits.btn_moonlight.contains(mx, my) {
                                if moon.installed {
                                    if let Some(ref argv) = moon.launch_argv {
                                        let _ = sysinfo::launch_detached(Path::new(&argv[0]), &argv[1..]);
                                    }
                                } else if tools.installer {
                                    if let Some(p) = sysinfo::tool("nfua-install") {
                                        let _ = sysinfo::launch_detached(&p, &["--page".into(), "browse".into(), "--entry".into(), "moonlight".into()]);
                                    }
                                }
                            } else if hits.btn_rem_services.contains(mx, my) && tools.services {
                                if let Some(p) = sysinfo::tool("nfua-services") {
                                    let args = if state.remote_st.ssh.installed {
                                        vec!["--select".into(), state.remote_st.ssh.unit.clone()]
                                    } else if state.remote_st.xrdp.installed {
                                        vec!["--select".into(), state.remote_st.xrdp.unit.clone()]
                                    } else {
                                        Vec::new()
                                    };
                                    let _ = sysinfo::launch_detached(&p, &args);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced pointer motion
        if let Some((mx, my)) = last_motion {
            if state.active_tab == 3
                && state.prot_tbl.sb_motion(hits.backups_table, true, state.prot_rows.len(), scale, mx, my)
            {
                dirty = true;
            }
            let nt = hits.tabs.iter().position(|r| r.contains(mx, my));
            let nid = if hits.btn_ok.contains(mx, my) {
                Some("ok")
            } else if hits.btn_cancel.contains(mx, my) {
                Some("cancel")
            } else if hits.btn_apply.contains(mx, my) {
                Some("apply")
            } else if hits.desc_input.contains(mx, my) {
                Some("desc")
            } else if hits.btn_change.contains(mx, my) {
                Some("change")
            } else if hits.link_tidy.contains(mx, my) {
                Some("tidy")
            } else if hits.btn_devmgr.contains(mx, my) {
                Some("devmgr")
            } else if hits.btn_perf.contains(mx, my) {
                Some("perf")
            } else if hits.btn_profiles.contains(mx, my) {
                Some("profiles")
            } else if hits.btn_startup.contains(mx, my) {
                Some("startup")
            } else if hits.btn_env.contains(mx, my) {
                Some("env")
            } else if hits.btn_restore.contains(mx, my) {
                Some("restore")
            } else if hits.btn_configure.contains(mx, my) {
                Some("cfg")
            } else if hits.btn_create.contains(mx, my) {
                Some("cre")
            } else if hits.btn_sun_install.contains(mx, my) {
                Some("sun_inst")
            } else if hits.chk_sun_auto.contains(mx, my) {
                Some("sun_auto")
            } else if hits.btn_sun_toggle.contains(mx, my) {
                Some("sun_tog")
            } else if hits.btn_sun_webui.contains(mx, my) {
                Some("sun_web")
            } else if hits.btn_sun_fw.contains(mx, my) {
                Some("sun_fw")
            } else if hits.btn_moonlight.contains(mx, my) {
                Some("moon")
            } else if hits.btn_rem_services.contains(mx, my) {
                Some("rem_svc")
            } else {
                None
            };
            if nt != state.hovered_tab || nid != state.hovered_id {
                state.hovered_tab = nt;
                state.hovered_id = nid;
                let cur = if nid == Some("desc") && state.desc_in.enabled {
                    CursorKind::Text
                } else if nt.is_some() || nid.is_some() {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(&conn, created.window, cur);
                dirty = true;
            }
        }

        if dirty {
            paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
            let _ = surf.present(&conn, created.window, created.gc, depth);
        }
    }

    // Persist outer geometry on close
    if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, created.root, created.window) {
        let _ = geom_store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
    }

    // SIGTERM / SIGINT (log-off): never block the session on a modal restart prompt.
    if state.restart_needed && !crate::idle::stop_requested() {
        let mut ctx = UiCtx {
            conn: &conn,
            screen_num,
            depth,
            scale,
            text: &mut text,
            icons: &mut icons,
            clip: &mut clip,
            cursors: &mut cursors,
            keys: &keys,
            pal,
            geom_store: &geom_store,
        };
        let mut noop = |_: &RustConnection| {};
        if let Some(ans) = show_message_dialog(
            &mut ctx,
            None,
            "NFUA OS",
            "You must restart your computer to apply these changes",
            Some("Before restarting, save any open files and close all programs."),
            MsgIcon::Info,
            &[("now", "Restart Now"), ("later", "Restart Later")],
            "later",
            &mut noop,
        ) {
            if ans == "now" && sysbus::gate().is_none() {
                let _ = session::leave_session(session::Leave::Reboot);
            }
        }
    }

    let _ = conn.unmap_window(created.window);
    surf.release(&conn);
    cursors.release(&conn);
    let _ = conn.free_gc(created.gc);
    let _ = conn.destroy_window(created.window);
    let _ = conn.sync();
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn apply_description(
    state: &mut AppState,
    conn: &RustConnection,
    screen_num: usize,
    depth: u8,
    scale: f32,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    cursors: &mut CursorManager,
    keys: &PhysicalKeys,
    pal: Palette,
    geom_store: &WindowGeomStore,
    win: Window,
    surf: &ShmSurface,
    gc: u32,
) -> bool {
    if !state.desc_changed() {
        return true;
    }
    let val = state.desc_in.text.trim().to_string();
    match HostnamedClient.set_pretty(&val) {
        Ok(()) => {
            state.pretty0 = val;
            log_change("description", &[], &[], &[]);
            true
        }
        Err(e) => {
            let mut ctx = UiCtx {
                conn,
                screen_num,
                depth,
                scale,
                text,
                icons,
                clip,
                cursors,
                keys,
                pal,
                geom_store,
            };
            let mut repaint = |c: &RustConnection| {
                let _ = surf.present(c, win, gc, depth);
            };
            let msg = if e.kind == "Dismissed" {
                "The computer description was not changed.\n\nThe password window was closed, so nothing was changed.".into()
            } else {
                format!("The computer description was not changed.\n\n{}", e.message)
            };
            show_message_dialog(&mut ctx, Some(win), "System Properties", &msg, None, if e.kind == "Dismissed" { MsgIcon::Info } else { MsgIcon::Error }, &[("ok", "OK")], "ok", &mut repaint);
            false
        }
    }
}
