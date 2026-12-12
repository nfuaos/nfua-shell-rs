//! Main native 200% HiDPI X11 Manager Window for NFUA Macros & Snippets.
//!
//! 1:1 pixel & behavior parity with `nfua_macros/app.py`:
//! - Zero-flicker MIT-SHM rendering (`background_pixmap = NONE`, single `shm::put_image`)
//! - `window_geom::WindowGeomStore` + `create_zero_flicker_window`
//! - `xcursor::CursorManager` HiDPI themed cursors
//! - `wheel::WheelCoalescer` 45ms burst coalescing
//! - `clipboard::ClipboardManager` native X11 clipboard
//! - `context_menu::show_context_menu_with_expose` (Theme menu, Kind filter, Table context menu)
//! - `dialogs` (`show_confirm_dialog`, `show_about_dialog`, `show_shortcuts_dialog`)

use crate::conflicts::{self, ConflictReport, KeybinderBinding};
use crate::daemon;
use crate::editor_ui;
use crate::engine;
use crate::gate;
use crate::model::{self, Rule};
use crate::store;
use crate::theme_ui::{self, Palette, Rgb};
use crate::widgets::{
    draw_button, draw_combo, draw_panel_card, draw_pill_badge, draw_rounded_box, draw_text,
    draw_toggle, draw_vscrollbar, sc, BtnStyle, TextInput, UiRect, TITLE_LPX, UI_LPX,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB,
    XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{ThemeCache, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::json;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Mapping, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const DEFAULT_LOG_W: i32 = 1040;
const DEFAULT_LOG_H: i32 = 700;
const MIN_LOG_W: i32 = 780;
const MIN_LOG_H: i32 = 520;
const XK_F1: u32 = 0xffbe;

fn main_events() -> EventMask {
    EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusTarget {
    Table,
    Search,
    PreviewQuery,
    PreviewClass,
    PreviewTitle,
    PreviewOut,
}

struct MainLayout {
    banner_r: UiRect,
    watcher_btn: UiRect,
    theme_btn: UiRect,
    corrupt_r: Option<UiRect>,
    search_r: UiRect,
    kind_r: UiRect,
    new_snip_btn: UiRect,
    new_macro_btn: UiRect,
    edit_btn: UiRect,
    del_btn: UiRect,
    conflicts_btn: UiRect,
    import_btn: UiRect,
    export_btn: UiRect,
    table_r: UiRect,
    table_hdr_r: UiRect,
    table_body_r: UiRect,
    col_x: [i32; 7], // 6 columns => 7 x boundaries
    row_h: i32,
    splitter_r: UiRect,
    preview_card_r: UiRect,
    preview_query_r: UiRect,
    preview_class_r: UiRect,
    preview_title_r: UiRect,
    sim_btn: UiRect,
    preview_out_r: UiRect,
    preview_wrap: bool,
    preview_lbl_y: i32,
}

fn kind_filter_label(k: &str) -> &'static str {
    i18n::tr(match k {
        "snippet" => "Snippets Only",
        "macro" => "Macros Only",
        _ => "All Rules",
    })
}

fn display_scope(scope: &model::Scope) -> String {
    if scope.mode == "global" {
        return i18n::tr("Global").to_string();
    }
    let mut pats = Vec::new();
    pats.extend(scope.wm_class.iter().cloned());
    pats.extend(scope.title.iter().cloned());
    let prefix = if scope.mode == "include" {
        i18n::tr("Only: ")
    } else {
        i18n::tr("Except: ")
    };
    let mut text = pats.join(", ");
    if text.chars().count() > 32 {
        let cut: String = text.chars().take(29).collect();
        text = format!("{cut}...");
    }
    format!("{prefix}{text}")
}

fn tr_pause_reason(raw: &str) -> String {
    let translated = i18n::tr_dyn(raw);
    if translated.as_ref() != raw {
        return translated.into_owned();
    }
    if let Some(rest) = raw.strip_prefix("Game window active (") {
        let game = i18n::tr("Game");
        return format!("{game} ({rest}");
    }
    raw.to_string()
}

fn btn_width(text_eng: &mut TextEngine, label: &str, min_lpx: f32, scale: f32) -> i32 {
    let tw = text_eng.measure_width(label, UI_LPX, scale, FontRole::UiRegular);
    (tw + sc(crate::widgets::BTN_PAD_LPX * 2.0 + 6.0, scale)).max(sc(min_lpx, scale))
}

struct AppState {
    rules: Vec<Rule>,
    corrupt_error: Option<String>,
    kb_bindings: Option<Vec<KeybinderBinding>>,
    conflict_report: ConflictReport,
    theme_choice: String,
    theme_mode: ThemeMode,
    theme_cache: ThemeCache,
    search_edit: TextInput,
    kind_filter: String,
    selected_id: Option<String>,
    table_scroll: usize,
    table_sb: Option<VScrollbar>,
    preview_query: TextInput,
    preview_class: TextInput,
    preview_title: TextInput,
    preview_lines: Vec<String>,
    preview_scroll: usize,
    preview_sb: Option<VScrollbar>,
    sb_drag: Option<(bool, i32)>,
    focus: FocusTarget,
    splitter_ratio: f32, // table share of splitter height (default 0.75 = 3:1)
    dragging_splitter: bool,
    status_text: String,
    status_kind: StatusKind,
    daemon_btn_text: String,
    daemon_btn_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Active,
    Paused,
    Idle,
}

impl AppState {
    fn new(kb_override: Option<Vec<KeybinderBinding>>) -> Self {
        let settings = store::load_settings(None);
        let theme_choice = settings.theme.clone();
        let theme_mode = theme_ui::resolve_mode(&theme_choice);
        let (doc, corrupt_error) = store::load_rules_checked(None, None);
        let mut st = Self {
            rules: doc.rules,
            corrupt_error,
            kb_bindings: kb_override,
            conflict_report: ConflictReport::default(),
            theme_choice,
            theme_mode,
            theme_cache: ThemeCache::new(),
            search_edit: TextInput::single(
                i18n::tr("Filter by name, trigger, hotkey, or scope…"),
                false,
            )
            .with_clear(),
            kind_filter: "all".to_string(),
            selected_id: None,
            table_scroll: 0,
            table_sb: None,
            preview_query: TextInput::single(
                i18n::tr("Type trigger (e.g. ';mail ') or hotkey (e.g. 'Ctrl+Alt+M')"),
                true,
            ),
            preview_class: TextInput::single(i18n::tr("Sim WM_CLASS (optional)"), false),
            preview_title: TextInput::single(i18n::tr("Sim Title (optional)"), false),
            preview_lines: Vec::new(),
            preview_scroll: 0,
            preview_sb: None,
            sb_drag: None,
            focus: FocusTarget::Table,
            splitter_ratio: 0.74,
            dragging_splitter: false,
            status_text: String::new(),
            status_kind: StatusKind::Idle,
            daemon_btn_text: i18n::tr("Start Watcher").into(),
            daemon_btn_enabled: false,
        };
        st.refresh_all(false);
        st
    }

    fn on_locale_changed(&mut self) {
        self.search_edit.placeholder =
            i18n::tr("Filter by name, trigger, hotkey, or scope…").into();
        self.preview_query.placeholder =
            i18n::tr("Type trigger (e.g. ';mail ') or hotkey (e.g. 'Ctrl+Alt+M')").into();
        self.preview_class.placeholder = i18n::tr("Sim WM_CLASS (optional)").into();
        self.preview_title.placeholder = i18n::tr("Sim Title (optional)").into();
        self.update_status_banner();
        self.update_preview();
    }

    fn ensure_kb_loaded(&mut self) -> Vec<KeybinderBinding> {
        if self.kb_bindings.is_none() {
            let (bindings, _) = conflicts::load_keybinder_bindings(Duration::from_secs(2));
            self.kb_bindings = Some(bindings);
        }
        self.kb_bindings.clone().unwrap_or_default()
    }

    fn filtered_rules(&self) -> Vec<&Rule> {
        let q = self.search_edit.text.trim().to_lowercase();
        self.rules
            .iter()
            .filter(|r| {
                if self.kind_filter != "all" && r.kind() != self.kind_filter {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                let trig = r.trigger_or_hotkey();
                let sc_raw = model::format_scope(r.scope());
                let sc_disp = display_scope(r.scope());
                let hay = format!("{} {} {} {} {}", r.name(), r.kind(), trig, sc_raw, sc_disp)
                    .to_lowercase();
                hay.contains(&q)
            })
            .collect()
    }

    fn selected_rule(&self) -> Option<&Rule> {
        let id = self.selected_id.as_deref()?;
        self.rules.iter().find(|r| r.id() == id)
    }

    fn refresh_all(&mut self, check_kb: bool) {
        let kb = if check_kb {
            self.ensure_kb_loaded()
        } else {
            self.kb_bindings.clone().unwrap_or_default()
        };
        self.conflict_report = conflicts::check_conflicts(&self.rules, Some(&kb));
        self.update_status_banner();
        self.update_preview();
    }

    fn update_status_banner(&mut self) {
        let enabled_cnt = self.rules.iter().filter(|r| r.enabled()).count();
        let snips = self
            .rules
            .iter()
            .filter(|r| r.enabled() && r.kind() == "snippet")
            .count();
        let macros = self
            .rules
            .iter()
            .filter(|r| r.enabled() && r.kind() == "macro")
            .count();
        let (writable, _) = gate::writes_allowed(None, false);
        let d_stat = if std::env::var_os("DISPLAY").is_some() {
            daemon::query_status(Duration::from_millis(150))
        } else {
            None
        };

        let is_en = i18n::current_locale() == "en";
        if !writable {
            self.status_kind = StatusKind::Paused;
            self.status_text = if is_en {
                format!(
                    "Read-only automation session — {snips} snippet(s), {macros} macro(s) enabled"
                )
            } else {
                format!(
                    "{} — {}: {snips}, {}: {macros} ({})",
                    i18n::tr("Read-Only"),
                    i18n::tr("Snippet"),
                    i18n::tr("Macro"),
                    i18n::tr("Enabled")
                )
            };
            self.daemon_btn_enabled = false;
            self.daemon_btn_text = i18n::tr("Read-Only").into();
        } else if let Some(ref st) = d_stat {
            if st.get("paused").and_then(|v| v.as_bool()).unwrap_or(false) {
                let reason_raw = st
                    .get("pause_reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Game / Fullscreen");
                self.status_kind = StatusKind::Paused;
                self.status_text = if is_en {
                    format!("Auto-Paused: {reason_raw}")
                } else {
                    format!("{}: {}", i18n::tr("Paused"), tr_pause_reason(reason_raw))
                };
            } else {
                let pid = st.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
                self.status_kind = StatusKind::Active;
                self.status_text = if is_en {
                    format!(
                        "Active (Watcher PID {pid}) — {snips} snippet(s), {macros} macro(s) enabled"
                    )
                } else {
                    format!(
                        "{} (PID {pid}) — {}: {snips}, {}: {macros}",
                        i18n::tr("Active"),
                        i18n::tr("Snippet"),
                        i18n::tr("Macro")
                    )
                };
            }
            self.daemon_btn_enabled = true;
            self.daemon_btn_text = i18n::tr("Stop Watcher").into();
        } else if enabled_cnt == 0 {
            self.status_kind = StatusKind::Idle;
            self.status_text =
                i18n::tr("Idle (0 rules enabled — zero-idle watcher stays stopped)").into();
            self.daemon_btn_enabled = false;
            self.daemon_btn_text = i18n::tr("Start Watcher").into();
        } else {
            self.status_kind = StatusKind::Active;
            self.status_text = if is_en {
                format!("Ready — {snips} snippet(s), {macros} macro(s) enabled (watcher stopped)")
            } else {
                format!(
                    "{} — {}: {snips}, {}: {macros} ({})",
                    i18n::tr("Ready"),
                    i18n::tr("Snippet"),
                    i18n::tr("Macro"),
                    i18n::tr("Stopped")
                )
            };
            self.daemon_btn_enabled = true;
            self.daemon_btn_text = i18n::tr("Start Watcher").into();
        }
    }

    fn update_preview(&mut self) {
        let q = self.preview_query.text.clone();
        let wcls = self.preview_class.text.trim().to_string();
        let wtitle = self.preview_title.text.trim().to_string();
        let text = if q.is_empty() {
            if let Some(r) = self.selected_rule() {
                let plan = engine::plan_rule(r, &wcls, &wtitle, None, "<clipboard>", "");
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            } else {
                i18n::tr("Type a trigger (e.g. ';mail ') or macro hotkey above, or select a rule and click Simulate Selected.").into()
            }
        } else {
            let plan = engine::plan_trigger(&self.rules, &q, &wcls, &wtitle, None, "<clipboard>");
            serde_json::to_string_pretty(&plan).unwrap_or_default()
        };
        self.preview_lines = text.lines().map(ToString::to_string).collect();
        self.preview_scroll = 0;
    }

    fn persist_rules(&mut self) -> Result<(), String> {
        match store::save_rules(&self.rules, None, None, false) {
            Ok(clean) => {
                self.rules = clean.rules;
                self.corrupt_error = None;
                let _ = daemon::reload_daemon(Duration::from_millis(300));
                Ok(())
            }
            Err(store::StoreError::Permission(e)) => {
                let (doc, _) = store::load_rules_checked(None, None);
                self.rules = doc.rules;
                Err(e)
            }
            Err(store::StoreError::Corrupt(e)) => {
                Err(format!("Cannot overwrite corrupt rules file:\n{e}"))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn set_theme(&mut self, choice: &str) {
        self.theme_choice = choice.to_string();
        let _ = store::save_setting("theme", &json!(choice), None);
        self.theme_mode = theme_ui::resolve_mode(&self.theme_choice);
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_layout(
    w: i32,
    h: i32,
    has_corrupt: bool,
    splitter_ratio: f32,
    scale: f32,
    text_eng: &mut TextEngine,
    watcher_label: &str,
    kind_filter: &str,
) -> MainLayout {
    let pad_x = sc(14.0, scale);
    let pad_y = sc(12.0, scale);
    let gap = sc(10.0, scale);
    let inner_w = (w - pad_x * 2).max(200);

    // Header banner card
    let banner_h = sc(60.0, scale);
    let banner_r = UiRect::new(pad_x, pad_y, inner_w, banner_h);
    let b_pad_x = sc(14.0, scale);
    let btn_h = sc(30.0, scale);
    let btn_y = banner_r.y + (banner_r.h - btn_h) / 2;
    let theme_w = btn_width(text_eng, i18n::tr("Theme ▾"), 94.0, scale);
    let watcher_w = btn_width(text_eng, watcher_label, 114.0, scale);
    let theme_btn = UiRect::new(banner_r.x + banner_r.w - b_pad_x - theme_w, btn_y, theme_w, btn_h);
    let watcher_btn = UiRect::new(theme_btn.x - sc(8.0, scale) - watcher_w, btn_y, watcher_w, btn_h);

    let mut cur_y = banner_r.y + banner_r.h + gap;

    // Optional corrupt banner
    let corrupt_r = if has_corrupt {
        let ch = sc(30.0, scale);
        let r = UiRect::new(pad_x, cur_y, inner_w, ch);
        cur_y += ch + gap;
        Some(r)
    } else {
        None
    };

    // Action & filter toolbar (wraps cleanly into 2 rows if single row would cramp search bar)
    let tb_h = sc(30.0, scale);
    let tb_gap = sc(6.0, scale);
    let kind_max_w = ["All Rules", "Snippets Only", "Macros Only"]
        .iter()
        .map(|k| {
            text_eng.measure_width(i18n::tr(k), UI_LPX, scale, FontRole::UiRegular)
                + sc(34.0, scale)
        })
        .max()
        .unwrap_or(0)
        .max(
            text_eng.measure_width(kind_filter_label(kind_filter), UI_LPX, scale, FontRole::UiRegular)
                + sc(34.0, scale),
        )
        .max(sc(106.0, scale));
    let new_s_w = btn_width(text_eng, i18n::tr("+ New Snippet"), 116.0, scale);
    let new_m_w = btn_width(text_eng, i18n::tr("+ New Macro"), 108.0, scale);
    let edit_w = btn_width(text_eng, i18n::tr("Edit"), 74.0, scale);
    let del_w = btn_width(text_eng, i18n::tr("Delete"), 80.0, scale);
    let cc_w = btn_width(text_eng, i18n::tr("Check Conflicts"), 116.0, scale);
    let imp_w = btn_width(text_eng, i18n::tr("Import…"), 84.0, scale);
    let exp_w = btn_width(text_eng, i18n::tr("Export…"), 84.0, scale);

    let mut action_ws = [new_s_w, new_m_w, edit_w, del_w, cc_w, imp_w, exp_w];
    let fixed_total = kind_max_w + action_ws.iter().sum::<i32>() + tb_gap * 8;
    let min_search_w = sc(150.0, scale);

    let (search_r, kind_r, action_rects, tb_bottom_y) = if fixed_total + min_search_w <= inner_w {
        let search_w = inner_w - fixed_total;
        let mut x = pad_x;
        let sr = UiRect::new(x, cur_y, search_w, tb_h);
        x += search_w + tb_gap;
        let kr = UiRect::new(x, cur_y, kind_max_w, tb_h);
        x += kind_max_w + tb_gap;
        let mut ars = [UiRect::default(); 7];
        for (i, w_i) in action_ws.iter().enumerate() {
            let rw = if i == 6 {
                (pad_x + inner_w - x).max(*w_i)
            } else {
                *w_i
            };
            ars[i] = UiRect::new(x, cur_y, rw, tb_h);
            x += rw + tb_gap;
        }
        (sr, kr, ars, cur_y + tb_h)
    } else {
        let r1_kind_w = kind_max_w.min((inner_w / 3).max(sc(100.0, scale)));
        let r1_search_w = (inner_w - r1_kind_w - tb_gap).max(sc(100.0, scale));
        let sr = UiRect::new(pad_x, cur_y, r1_search_w, tb_h);
        let kr = UiRect::new(pad_x + r1_search_w + tb_gap, cur_y, inner_w - r1_search_w - tb_gap, tb_h);
        let y2 = cur_y + tb_h + tb_gap;
        let act_total: i32 = action_ws.iter().sum::<i32>() + tb_gap * 6;
        if act_total > inner_w {
            let avail = (inner_w - tb_gap * 6).max(140);
            let sum_b: i32 = action_ws.iter().sum::<i32>().max(1);
            for wref in &mut action_ws {
                *wref = ((*wref as i64 * avail as i64) / sum_b as i64) as i32;
            }
        }
        let mut ars = [UiRect::default(); 7];
        let mut x = pad_x;
        for (i, w_i) in action_ws.iter().enumerate() {
            ars[i] = UiRect::new(x, y2, *w_i, tb_h);
            x += *w_i + tb_gap;
        }
        (sr, kr, ars, y2 + tb_h)
    };
    let [new_snip_btn, new_macro_btn, edit_btn, del_btn, conflicts_btn, import_btn, export_btn] =
        action_rects;

    cur_y = tb_bottom_y + gap;

    // Live Dry-Run Preview bar calculation before vertical split so wrapped mode gets proper min height
    let p_pad_x = sc(12.0, scale);
    let p_pad_y = sc(10.0, scale);
    let p_gap = sc(8.0, scale);
    let prev_bar_w = sc(3.0, scale).max(2);
    let prev_lbl = i18n::tr("Live Dry-Run Preview");
    let prev_lbl_w = text_eng.measure_width(prev_lbl, UI_LPX, scale, FontRole::UiBold)
        + prev_bar_w
        + sc(22.0, scale);
    let sim_w = btn_width(text_eng, i18n::tr("Simulate Selected"), 132.0, scale);
    let preview_wrap = prev_lbl_w + sim_w + sc(260.0, scale) > inner_w - p_pad_x * 2;
    let (_, _, ui_lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiBold);

    // Vertical splitter area
    let rem_h = (h - cur_y - pad_y).max(sc(220.0, scale));
    let split_h = sc(10.0, scale);
    let min_prev_h = if preview_wrap {
        sc(142.0, scale) + ui_lh + sc(6.0, scale)
    } else {
        sc(142.0, scale)
    };
    let max_prev_h = sc(260.0, scale).max(min_prev_h + sc(20.0, scale));
    let desired_table_h = ((rem_h - split_h) as f32 * splitter_ratio).round() as i32;
    let prev_h = (rem_h - split_h - desired_table_h).clamp(min_prev_h, max_prev_h);
    let table_h = (rem_h - split_h - prev_h).max(sc(100.0, scale));

    let table_r = UiRect::new(pad_x, cur_y, inner_w, table_h);
    let card_pad_x = sc(8.0, scale);
    let card_pad_y = sc(7.0, scale);
    let hdr_h = sc(28.0, scale);
    let hdr_gap = sc(4.0, scale);
    let table_hdr_r = UiRect::new(
        table_r.x + card_pad_x,
        table_r.y + card_pad_y,
        (table_r.w - card_pad_x * 2).max(40),
        hdr_h,
    );
    let table_body_r = UiRect::new(
        table_r.x + card_pad_x,
        table_hdr_r.y + table_hdr_r.h + hdr_gap,
        (table_r.w - card_pad_x * 2).max(40),
        (table_r.h - hdr_h - card_pad_y * 2 - hdr_gap).max(20),
    );
    let row_h = sc(32.0, scale);

    // Column layout: On | Name (stretch) | Type | Trigger/Hotkey | Scope | Status
    let c0_w = (text_eng.measure_width(i18n::tr("On"), UI_LPX, scale, FontRole::UiBold)
        + sc(18.0, scale))
    .max(sc(52.0, scale));
    let c2_w = ["Type", "Snippet", "Macro"]
        .iter()
        .map(|s| {
            text_eng.measure_width(i18n::tr(s), UI_LPX, scale, FontRole::UiBold)
                + sc(34.0, scale)
        })
        .max()
        .unwrap_or(0)
        .max(sc(84.0, scale));
    let c3_w = sc(146.0, scale);
    let c4_w = sc(162.0, scale);
    let c5_need = ["Status", "Conflict", "Warning", "Disabled", "OK"]
        .iter()
        .map(|s| {
            text_eng.measure_width(i18n::tr(s), UI_LPX, scale, FontRole::UiBold)
                + sc(42.0, scale)
        })
        .max()
        .unwrap_or(0)
        .max(sc(112.0, scale));
    let c5_w = c5_need.min((table_hdr_r.w / 4).max(sc(96.0, scale)));
    let c1_w = (table_hdr_r.w - (c0_w + c2_w + c3_w + c4_w + c5_w)).max(sc(130.0, scale));
    let tx = table_hdr_r.x;
    let col_x = [
        tx,
        tx + c0_w,
        tx + c0_w + c1_w,
        tx + c0_w + c1_w + c2_w,
        tx + c0_w + c1_w + c2_w + c3_w,
        tx + c0_w + c1_w + c2_w + c3_w + c4_w,
        tx + table_hdr_r.w,
    ];

    let splitter_r = UiRect::new(pad_x, table_r.y + table_r.h, inner_w, split_h);

    // Live Dry-Run Preview card
    let preview_card_r = UiRect::new(pad_x, splitter_r.y + splitter_r.h, inner_w, prev_h);
    let preview_lbl_y = preview_card_r.y + p_pad_y;
    let py = if preview_wrap {
        preview_lbl_y + ui_lh + sc(6.0, scale)
    } else {
        preview_lbl_y
    };
    let inputs_left = if preview_wrap {
        preview_card_r.x + p_pad_x
    } else {
        preview_card_r.x + p_pad_x + prev_lbl_w + p_gap
    };
    let flex_avail = (preview_card_r.x + preview_card_r.w - p_pad_x - inputs_left - sim_w - p_gap * 3)
        .max(sc(180.0, scale));
    let q_w = flex_avail / 2;
    let c_w = (flex_avail - q_w) / 2;
    let t_w = flex_avail - q_w - c_w;
    let mut px = inputs_left;
    let preview_query_r = UiRect::new(px, py, q_w, tb_h);
    px += q_w + p_gap;
    let preview_class_r = UiRect::new(px, py, c_w, tb_h);
    px += c_w + p_gap;
    let preview_title_r = UiRect::new(px, py, t_w, tb_h);
    px += t_w + p_gap;
    let sim_btn = UiRect::new(
        px,
        py,
        (preview_card_r.x + preview_card_r.w - p_pad_x - px).max(sc(90.0, scale)),
        tb_h,
    );

    let out_y = py + tb_h + sc(8.0, scale);
    let preview_out_r = UiRect::new(
        preview_card_r.x + p_pad_x,
        out_y,
        preview_card_r.w - p_pad_x * 2,
        (preview_card_r.y + preview_card_r.h - p_pad_y - out_y).max(sc(40.0, scale)),
    );

    MainLayout {
        banner_r,
        watcher_btn,
        theme_btn,
        corrupt_r,
        search_r,
        kind_r,
        new_snip_btn,
        new_macro_btn,
        edit_btn,
        del_btn,
        conflicts_btn,
        import_btn,
        export_btn,
        table_r,
        table_hdr_r,
        table_body_r,
        col_x,
        row_h,
        splitter_r,
        preview_card_r,
        preview_query_r,
        preview_class_r,
        preview_title_r,
        sim_btn,
        preview_out_r,
        preview_wrap,
        preview_lbl_y,
    }
}

/// Defers the main-window repaint while more X events are already queued, so a burst of
/// events costs one repaint instead of one per event.
#[derive(Debug, Default)]
pub(crate) struct PaintCoalescer {
    owed: bool,
}

impl PaintCoalescer {
    /// A repaint was requested but deferred.
    #[cfg(test)]
    pub(crate) fn owed(&self) -> bool {
        self.owed
    }

    /// Record one handled event; returns true when the window must be painted now.
    pub(crate) fn should_paint(&mut self, dirty: bool, more_queued: bool) -> bool {
        let want = dirty || self.owed;
        if want && more_queued {
            self.owed = true;
            return false;
        }
        self.owed = false;
        want
    }

    /// After handling one event: peek for a queued follow-up event (stashed in `pending`) and
    /// return true when the window must be painted now.
    pub(crate) fn settle(
        &mut self,
        conn: &RustConnection,
        dirty: bool,
        pending: &mut Option<Event>,
    ) -> bool {
        let more_queued = (dirty || self.owed)
            && match conn.poll_for_event() {
                Ok(Some(next)) => {
                    *pending = Some(next);
                    true
                }
                _ => false,
            };
        self.should_paint(dirty, more_queued)
    }
}

/// Next event to handle: the one stashed by [`PaintCoalescer::settle`], else block for one.
pub(crate) fn next_event(conn: &RustConnection, pending: &mut Option<Event>) -> Option<Event> {
    pending.take().or_else(|| conn.wait_for_event().ok())
}

fn render_main(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    mouse: (i32, i32),
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let lay = compute_layout(
        w,
        h,
        st.corrupt_error.is_some(),
        st.splitter_ratio,
        scale,
        text_eng,
        &st.daemon_btn_text,
        &st.kind_filter,
    );
    let b1 = sc(1.0, scale).max(1);
    let (asc, _, lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let (t_asc, _, t_lh) = text_eng.line_metrics(TITLE_LPX, scale, FontRole::UiBold);
    let (m_asc, _, m_lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::Mono);

    surf.clear(pal.window);

    // 1. Header Banner Card (C6 Titanium Neon elevated card + strict 90° sharp 3×3 NFUA emblem)
    draw_panel_card(surf, lay.banner_r, scale, pal);
    let logo_sz = sc(28.0, scale);
    let logo_x = lay.banner_r.x + sc(14.0, scale);
    let logo_y = lay.banner_r.y + (lay.banner_r.h - logo_sz) / 2;
    surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

    let tx = logo_x + logo_sz + sc(12.0, scale);
    let title_y = lay.banner_r.y + sc(9.0, scale);
    let title_max_w = (lay.watcher_btn.x - tx - sc(12.0, scale)).max(40);
    let title_elided =
        text_eng.elide_right(i18n::tr(model::NAME), title_max_w, TITLE_LPX, scale, FontRole::UiBold);
    draw_text(
        surf,
        text_eng,
        &title_elided,
        tx,
        title_y + t_asc,
        TITLE_LPX,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let status_col: Rgb = match st.status_kind {
        StatusKind::Active => pal.ok,
        StatusKind::Paused => pal.paused,
        StatusKind::Idle => pal.idle,
    };
    let dot_sz = sc(7.0, scale).max(5);
    let status_y = title_y + t_lh + sc(4.0, scale);
    fill_rounded_rect(
        surf,
        tx,
        status_y + (lh - dot_sz) / 2,
        dot_sz,
        dot_sz,
        dot_sz / 2,
        status_col,
    );
    let status_tx = tx + dot_sz + sc(7.0, scale);
    let status_max_w = (lay.watcher_btn.x - status_tx - sc(12.0, scale)).max(40);
    let status_elided =
        text_eng.elide_right(&st.status_text, status_max_w, UI_LPX, scale, FontRole::UiBold);
    draw_text(
        surf,
        text_eng,
        &status_elided,
        status_tx,
        status_y + asc,
        UI_LPX,
        scale,
        FontRole::UiBold,
        status_col,
    );

    draw_button(
        surf,
        text_eng,
        pal,
        lay.watcher_btn,
        &st.daemon_btn_text,
        BtnStyle::Normal,
        lay.watcher_btn.contains(mouse.0, mouse.1),
        false,
        st.daemon_btn_enabled,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.theme_btn,
        i18n::tr("Theme ▾"),
        BtnStyle::Normal,
        lay.theme_btn.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );

    // 2. Optional corrupt warning pill banner
    if let (Some(cr), Some(err)) = (lay.corrupt_r, st.corrupt_error.as_deref()) {
        draw_rounded_box(
            surf,
            cr,
            pal.pill_err_bg,
            mix_rgb(pal.tok.border, pal.tok.danger, 0.55),
            b1,
            pal.tok.r_input,
            scale,
        );
        let msg = if i18n::current_locale() == "en" {
            format!(
                "Warning: existing rules file could not be loaded ({err}). Showing empty list; file left untouched."
            )
        } else {
            format!("{}: {err}", i18n::tr("Warning"))
        };
        let pad_msg = sc(12.0, scale);
        let shown = text_eng.elide_right(&msg, (cr.w - pad_msg * 2).max(20), UI_LPX, scale, FontRole::UiBold);
        draw_text(
            surf,
            text_eng,
            &shown,
            cr.x + pad_msg,
            cr.y + (cr.h - lh) / 2 + asc,
            UI_LPX,
            scale,
            FontRole::UiBold,
            pal.conflict,
        );
    }

    // 3. Action & Filter Toolbar
    st.search_edit.draw(
        surf,
        text_eng,
        pal,
        lay.search_r,
        (
            st.focus == FocusTarget::Search,
            lay.search_r.contains(mouse.0, mouse.1),
        ),
        scale,
    );
    draw_combo(
        surf,
        text_eng,
        pal,
        lay.kind_r,
        kind_filter_label(&st.kind_filter),
        lay.kind_r.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    let has_sel = st.selected_rule().is_some();
    draw_button(
        surf,
        text_eng,
        pal,
        lay.new_snip_btn,
        i18n::tr("+ New Snippet"),
        BtnStyle::Primary,
        lay.new_snip_btn.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.new_macro_btn,
        i18n::tr("+ New Macro"),
        BtnStyle::Primary,
        lay.new_macro_btn.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.edit_btn,
        i18n::tr("Edit"),
        BtnStyle::Normal,
        lay.edit_btn.contains(mouse.0, mouse.1),
        false,
        has_sel,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.del_btn,
        i18n::tr("Delete"),
        BtnStyle::Danger,
        lay.del_btn.contains(mouse.0, mouse.1),
        false,
        has_sel,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.conflicts_btn,
        i18n::tr("Check Conflicts"),
        BtnStyle::Normal,
        lay.conflicts_btn.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.import_btn,
        i18n::tr("Import…"),
        BtnStyle::Normal,
        lay.import_btn.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.export_btn,
        i18n::tr("Export…"),
        BtnStyle::Normal,
        lay.export_btn.contains(mouse.0, mouse.1),
        false,
        true,
        scale,
    );

    // 4. Rules Table Card
    draw_panel_card(surf, lay.table_r, scale, pal);
    let hdr_rad = ModernTokens::radius_px(8, lay.table_hdr_r.w, lay.table_hdr_r.h, scale);
    fill_rounded_rect(
        surf,
        lay.table_hdr_r.x,
        lay.table_hdr_r.y,
        lay.table_hdr_r.w,
        lay.table_hdr_r.h,
        hdr_rad,
        pal.bar,
    );
    let headers = [
        i18n::tr("On"),
        i18n::tr("Name"),
        i18n::tr("Type"),
        i18n::tr("Trigger / Hotkey"),
        i18n::tr("Scope"),
        i18n::tr("Status"),
    ];
    for (ci, title) in headers.iter().enumerate() {
        let cx = lay.col_x[ci];
        let cw = lay.col_x[ci + 1] - cx;
        if ci > 0 {
            let sep_pad = sc(6.0, scale);
            surf.fill_rect(
                cx,
                lay.table_hdr_r.y + sep_pad,
                b1,
                (lay.table_hdr_r.h - sep_pad * 2).max(4),
                pal.line,
            );
        }
        let shown = text_eng.elide_right(
            title,
            (cw - sc(12.0, scale)).max(8),
            UI_LPX,
            scale,
            FontRole::UiBold,
        );
        draw_text(
            surf,
            text_eng,
            &shown,
            cx + sc(8.0, scale),
            lay.table_hdr_r.y + (lay.table_hdr_r.h - lh) / 2 + asc,
            UI_LPX,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
    }

    let filtered: Vec<Rule> = st.filtered_rules().into_iter().cloned().collect();
    let vis_rows = (lay.table_body_r.h / lay.row_h.max(1)).max(1) as usize;
    st.table_scroll = st.table_scroll.min(filtered.len().saturating_sub(vis_rows));
    let sb_w = if filtered.len() > vis_rows {
        sc(14.0, scale)
    } else {
        0
    };
    let tog_w = sc(30.0, scale);
    let tog_h = sc(16.0, scale);
    let badge_h = sc(20.0, scale);

    if filtered.is_empty() {
        let empty_msg = i18n::tr("No rules match — click + New Snippet or + New Macro to create one.");
        let shown = text_eng.elide_right(
            empty_msg,
            (lay.table_body_r.w - sc(24.0, scale)).max(40),
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        let ew = text_eng.measure_width(&shown, UI_LPX, scale, FontRole::UiRegular);
        draw_text(
            surf,
            text_eng,
            &shown,
            lay.table_body_r.x + (lay.table_body_r.w - ew) / 2,
            lay.table_body_r.y + (lay.table_body_r.h - lh) / 2 + asc,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    for (idx, rule) in filtered
        .iter()
        .enumerate()
        .skip(st.table_scroll)
        .take(vis_rows)
    {
        let row_i = idx - st.table_scroll;
        let ry = lay.table_body_r.y + row_i as i32 * lay.row_h;
        let row_pad_y = sc(1.0, scale);
        let row_r = UiRect::new(
            lay.table_body_r.x,
            ry + row_pad_y,
            (lay.table_body_r.w - sb_w).max(20),
            (lay.row_h - row_pad_y * 2).max(16),
        );
        let row_rad = ModernTokens::radius_px(8, row_r.w, row_r.h, scale);
        let is_sel = st.selected_id.as_deref() == Some(rule.id());
        let is_hov = row_r.contains(mouse.0, mouse.1);

        if is_sel {
            fill_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, pal.selected);
            let sel_bdr = mix_rgb(pal.tok.border, pal.accent, if pal.light { 0.30 } else { 0.45 });
            stroke_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, b1, sel_bdr);
            let bar_w = sc(pal.tok.accent_bar_w as f32, scale).max(3);
            let bar_h = (row_r.h - sc(10.0, scale)).max(sc(10.0, scale));
            fill_rounded_rect(
                surf,
                row_r.x + sc(2.0, scale),
                row_r.y + (row_r.h - bar_h) / 2,
                bar_w,
                bar_h,
                bar_w / 2,
                pal.accent,
            );
        } else if is_hov {
            fill_rounded_rect(
                surf,
                row_r.x,
                row_r.y,
                row_r.w,
                row_r.h,
                row_rad,
                pal.hover_list,
            );
        } else if row_i % 2 == 1 {
            fill_rounded_rect(surf, row_r.x, row_r.y, row_r.w, row_r.h, row_rad, pal.alt_row);
        }

        let row_fg = if !rule.enabled() {
            pal.text_dim
        } else if is_sel {
            pal.selected_text
        } else {
            pal.text
        };

        // Col 0: Code C pill toggle switch
        let c0_span = lay.col_x[1] - lay.col_x[0];
        let tx_tog = lay.col_x[0] + ((c0_span - tog_w) / 2).max(sc(8.0, scale));
        let ty_tog = ry + (lay.row_h - tog_h) / 2;
        let tog_r = UiRect::new(tx_tog, ty_tog, tog_w, tog_h);
        draw_toggle(
            surf,
            pal,
            tx_tog,
            ty_tog,
            tog_w,
            tog_h,
            rule.enabled(),
            tog_r.contains(mouse.0, mouse.1),
            scale,
        );

        let pad_c = sc(8.0, scale);
        // Col 1: Name
        let name_role = if rule.enabled() {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let c1_w = (lay.col_x[2] - lay.col_x[1] - pad_c * 2).max(10);
        let name_s = text_eng.elide_right(rule.name(), c1_w, UI_LPX, scale, name_role);
        draw_text(
            surf,
            text_eng,
            &name_s,
            lay.col_x[1] + pad_c,
            ry + (lay.row_h - lh) / 2 + asc,
            UI_LPX,
            scale,
            name_role,
            row_fg,
        );

        // Col 2: Type semantic pill badge
        let (type_s, type_bg, type_fg) = if rule.kind() == "snippet" {
            (i18n::tr("Snippet"), pal.pill_snippet_bg, pal.pill_snippet_fg)
        } else {
            (i18n::tr("Macro"), pal.pill_macro_bg, pal.pill_macro_fg)
        };
        let c2_avail = (lay.col_x[3] - lay.col_x[2] - pad_c * 2).max(24);
        draw_pill_badge(
            surf,
            text_eng,
            pal,
            lay.col_x[2] + pad_c,
            ry + (lay.row_h - badge_h) / 2,
            badge_h,
            c2_avail,
            type_s,
            type_bg,
            type_fg,
            None,
            scale,
        );

        // Col 3: Trigger / Hotkey (Monospace keycap pill)
        let c3_avail = (lay.col_x[4] - lay.col_x[3] - pad_c * 2).max(18);
        let key_pad = sc(7.0, scale);
        let trig_s = text_eng.elide_right(
            rule.trigger_or_hotkey(),
            (c3_avail - key_pad * 2).max(10),
            UI_LPX,
            scale,
            FontRole::Mono,
        );
        let trig_tw = text_eng.measure_width(&trig_s, UI_LPX, scale, FontRole::Mono);
        let chip_w = (trig_tw + key_pad * 2).min(c3_avail);
        let chip_h = sc(22.0, scale);
        let chip_r = UiRect::new(
            lay.col_x[3] + pad_c,
            ry + (lay.row_h - chip_h) / 2,
            chip_w,
            chip_h,
        );
        draw_rounded_box(
            surf,
            chip_r,
            if is_sel { pal.tok.card } else { pal.chip_bg },
            if is_sel { pal.accent } else { pal.line },
            b1,
            6,
            scale,
        );
        draw_text(
            surf,
            text_eng,
            &trig_s,
            chip_r.x + key_pad,
            chip_r.y + (chip_r.h - m_lh) / 2 + m_asc,
            UI_LPX,
            scale,
            FontRole::Mono,
            row_fg,
        );

        // Col 4: Scope
        let c4_w = (lay.col_x[5] - lay.col_x[4] - pad_c * 2).max(10);
        let scope_s = text_eng.elide_right(
            &display_scope(rule.scope()),
            c4_w,
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        let scope_fg = if rule.scope().mode == "global" {
            pal.text_dim
        } else {
            row_fg
        };
        draw_text(
            surf,
            text_eng,
            &scope_s,
            lay.col_x[4] + pad_c,
            ry + (lay.row_h - lh) / 2 + asc,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            scope_fg,
        );

        // Col 5: Status semantic pill with leading status dot
        let (st_lbl, st_bg, st_fg, st_dot) =
            if let Some(hits) = st.conflict_report.by_rule.get(rule.id()) {
                let has_err = hits.iter().any(|h| h.severity == "error");
                if has_err {
                    (i18n::tr("Conflict"), pal.pill_err_bg, pal.conflict, Some(pal.tok.danger))
                } else {
                    (i18n::tr("Warning"), pal.pill_warn_bg, pal.warn, Some(pal.tok.warning))
                }
            } else if !rule.enabled() {
                (i18n::tr("Disabled"), pal.tok.card2, pal.text_dim, Some(pal.text_faint))
            } else {
                (i18n::tr("OK"), pal.pill_ok_bg, pal.ok, Some(pal.tok.success))
            };
        let c5_avail = (lay.col_x[6] - lay.col_x[5] - pad_c * 2 - sb_w).max(24);
        draw_pill_badge(
            surf,
            text_eng,
            pal,
            lay.col_x[5] + pad_c,
            ry + (lay.row_h - badge_h) / 2,
            badge_h,
            c5_avail,
            st_lbl,
            st_bg,
            st_fg,
            st_dot,
            scale,
        );
    }

    st.table_sb = if sb_w > 0 {
        let track = UiRect::new(
            lay.table_body_r.x + lay.table_body_r.w - sb_w,
            lay.table_body_r.y,
            sb_w,
            lay.table_body_r.h,
        );
        let active = matches!(st.sb_drag, Some((false, _)));
        let hov = st.table_sb.is_some_and(|sb| sb.hit_track(mouse.0, mouse.1))
            || track.contains(mouse.0, mouse.1);
        draw_vscrollbar(
            surf,
            pal,
            track,
            filtered.len(),
            vis_rows,
            st.table_scroll,
            scale,
            hov,
            active,
        )
    } else {
        None
    };

    // 5. Sleek Code C splitter pill handle
    let grip_w = sc(44.0, scale);
    let grip_h = sc(4.0, scale).max(3);
    let grip_x = lay.splitter_r.x + (lay.splitter_r.w - grip_w) / 2;
    let grip_y = lay.splitter_r.y + (lay.splitter_r.h - grip_h) / 2;
    let grip_col = if st.dragging_splitter || lay.splitter_r.contains(mouse.0, mouse.1) {
        pal.accent
    } else {
        pal.tok.border_strong
    };
    fill_rounded_rect(surf, grip_x, grip_y, grip_w, grip_h, grip_h / 2, grip_col);

    // 6. Live Dry-Run Preview Card
    draw_panel_card(surf, lay.preview_card_r, scale, pal);
    let prev_bar_w = sc(3.0, scale).max(2);
    let prev_bar_h = sc(14.0, scale);
    let prev_bar_x = lay.preview_card_r.x + sc(12.0, scale);
    let hdr_row_h = if lay.preview_wrap { lh } else { lay.preview_query_r.h };
    fill_rounded_rect(
        surf,
        prev_bar_x,
        lay.preview_lbl_y + (hdr_row_h - prev_bar_h) / 2,
        prev_bar_w,
        prev_bar_h,
        prev_bar_w / 2,
        pal.accent,
    );
    let prev_lbl_x = prev_bar_x + prev_bar_w + sc(7.0, scale);
    let prev_lbl_max_w = if lay.preview_wrap {
        (lay.preview_card_r.x + lay.preview_card_r.w - sc(12.0, scale) - prev_lbl_x).max(40)
    } else {
        (lay.preview_query_r.x - sc(8.0, scale) - prev_lbl_x).max(40)
    };
    let prev_lbl_shown = text_eng.elide_right(
        i18n::tr("Live Dry-Run Preview"),
        prev_lbl_max_w,
        UI_LPX,
        scale,
        FontRole::UiBold,
    );
    draw_text(
        surf,
        text_eng,
        &prev_lbl_shown,
        prev_lbl_x,
        lay.preview_lbl_y + (hdr_row_h - lh) / 2 + asc,
        UI_LPX,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    st.preview_query.draw(
        surf,
        text_eng,
        pal,
        lay.preview_query_r,
        (
            st.focus == FocusTarget::PreviewQuery,
            lay.preview_query_r.contains(mouse.0, mouse.1),
        ),
        scale,
    );
    st.preview_class.draw(
        surf,
        text_eng,
        pal,
        lay.preview_class_r,
        (
            st.focus == FocusTarget::PreviewClass,
            lay.preview_class_r.contains(mouse.0, mouse.1),
        ),
        scale,
    );
    st.preview_title.draw(
        surf,
        text_eng,
        pal,
        lay.preview_title_r,
        (
            st.focus == FocusTarget::PreviewTitle,
            lay.preview_title_r.contains(mouse.0, mouse.1),
        ),
        scale,
    );
    draw_button(
        surf,
        text_eng,
        pal,
        lay.sim_btn,
        i18n::tr("Simulate Selected"),
        BtnStyle::Normal,
        lay.sim_btn.contains(mouse.0, mouse.1),
        false,
        has_sel,
        scale,
    );

    // Preview JSON output pane (inset Code C rounded container)
    let out_focused = st.focus == FocusTarget::PreviewOut;
    let out_border = if out_focused {
        pal.field_border_focus
    } else {
        pal.line
    };
    let out_bt = if out_focused { sc(2.0, scale).max(2) } else { b1 };
    draw_rounded_box(
        surf,
        lay.preview_out_r,
        pal.bar,
        out_border,
        out_bt,
        pal.tok.r_input,
        scale,
    );
    let out_pad = sc(8.0, scale);
    let line_step = m_lh + sc(2.0, scale);
    let vis_out = ((lay.preview_out_r.h - out_pad * 2) / line_step.max(1)).max(1) as usize;
    st.preview_scroll = st.preview_scroll.min(st.preview_lines.len().saturating_sub(vis_out));
    let out_sb_w = if st.preview_lines.len() > vis_out {
        sc(14.0, scale)
    } else {
        0
    };
    let max_out_w = (lay.preview_out_r.w - out_pad * 2 - out_sb_w).max(20);
    for (i, line) in st
        .preview_lines
        .iter()
        .skip(st.preview_scroll)
        .take(vis_out)
        .enumerate()
    {
        let ly = lay.preview_out_r.y + out_pad + i as i32 * line_step;
        let shown = text_eng.elide_right(line, max_out_w, UI_LPX, scale, FontRole::Mono);
        draw_text(
            surf,
            text_eng,
            &shown,
            lay.preview_out_r.x + out_pad,
            ly + m_asc,
            UI_LPX,
            scale,
            FontRole::Mono,
            pal.field_text,
        );
    }
    st.preview_sb = if out_sb_w > 0 {
        let track = UiRect::new(
            lay.preview_out_r.x + lay.preview_out_r.w - out_sb_w - sc(4.0, scale),
            lay.preview_out_r.y + sc(4.0, scale),
            out_sb_w,
            (lay.preview_out_r.h - sc(8.0, scale)).max(8),
        );
        let active = matches!(st.sb_drag, Some((true, _)));
        let hov = st.preview_sb.is_some_and(|sb| sb.hit_track(mouse.0, mouse.1))
            || track.contains(mouse.0, mouse.1);
        draw_vscrollbar(
            surf,
            pal,
            track,
            st.preview_lines.len(),
            vis_out,
            st.preview_scroll,
            scale,
            hov,
            active,
        )
    } else {
        None
    };
}

fn screen_anchor(conn: &RustConnection, root: Window, win: Window, r: UiRect) -> (i32, i32) {
    if let Ok(cookie) = conn.translate_coordinates(win, root, r.x as i16, (r.y + r.h) as i16) {
        if let Ok(rep) = cookie.reply() {
            return (rep.dst_x as i32, rep.dst_y as i32);
        }
    }
    (r.x, r.y + r.h)
}

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text_eng: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) {
    let bullets = [
        i18n::tr("Text snippets with endchar or immediate triggers, template variables, and rotating phrases"),
        i18n::tr("Multi-step desktop macros with modifier-required hotkeys and safe ordered steps"),
        i18n::tr("Zero-idle event-driven X11 watcher with automatic Game Mode and Fullscreen pause"),
        i18n::tr("On-demand conflict checker against NFUA Key Binder and internal rules"),
    ];
    let shortcuts = [
        ("Ctrl+N", i18n::tr("New Snippet")),
        ("Ctrl+M", i18n::tr("New Macro")),
        ("Enter", i18n::tr("Edit selected rule")),
        ("Space", i18n::tr("Toggle rule enabled")),
        ("Delete", i18n::tr("Delete selected rule")),
        ("F1", i18n::tr("About NFUA Macros & Snippets")),
    ];
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text_eng,
        scale,
        light,
        &AboutInfo {
            app_name: i18n::tr(model::NAME),
            version: model::VERSION,
            summary: i18n::tr("Power-user desktop automation for NFUA OS: text expansion snippets (hotstrings) and safe multi-step desktop macros."),
            bullets: &bullets,
            shortcuts: &shortcuts,
            footer: i18n::tr("NFUA OS — Native X11 Rust Edition"),
        },
        repaint,
    );
}

fn show_shortcuts(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text_eng: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) {
    let ud = i18n::tr("Up / Down");
    let mgr_items = [
        ("Ctrl+N", i18n::tr("Create a new text snippet")),
        ("Ctrl+M", i18n::tr("Create a new multi-step macro")),
        ("Enter", i18n::tr("Edit selected rule")),
        ("Space", i18n::tr("Toggle enabled checkbox on selected rule")),
        ("Delete", i18n::tr("Delete selected rule")),
        (ud, i18n::tr("Move table selection")),
        ("Ctrl+F", i18n::tr("Focus rule search filter")),
    ];
    let ed_items = [
        ("Tab", i18n::tr("Move focus to next field")),
        ("Esc", i18n::tr("Close dialog (prompts if unsaved)")),
        ("F1", i18n::tr("About NFUA Macros & Snippets")),
    ];
    let groups = [
        (i18n::tr("Rules Manager"), &mgr_items[..]),
        (i18n::tr("Editors & Help"), &ed_items[..]),
    ];
    dialogs::show_shortcuts_dialog(
        conn,
        screen_num,
        win,
        text_eng,
        scale,
        light,
        i18n::tr("Keyboard Shortcuts"),
        &groups,
        repaint,
    );
}

/// Launch the native X11 Manager Window.
pub fn run_gui(theme_override: Option<String>, _standalone: bool) -> i32 {
    i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{}: cannot connect to X11 display", model::APP);
        return 1;
    };
    let root = conn.setup().roots[screen_num].root;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let Some(mut text_eng) = TextEngine::new(None) else {
        eprintln!("{}: failed to initialize FreeType/Fontconfig text engine", model::APP);
        return 1;
    };
    let mut icons = IconLoader::new();
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: clipboard init failed: {e}", model::APP);
            return 1;
        }
    };

    let geom_store = WindowGeomStore::for_app(model::CONFIG_APP).ok();
    let default_w = sc(DEFAULT_LOG_W as f32, scale).max(200) as u32;
    let default_h = sc(DEFAULT_LOG_H as f32, scale).max(200) as u32;
    let min_w = sc(MIN_LOG_W as f32, scale).max(200) as u32;
    let min_h = sc(MIN_LOG_H as f32, scale).max(200) as u32;
    let saved = geom_store
        .as_ref()
        .and_then(|s| s.load("main", scale))
        .unwrap_or_else(|| SavedGeom::new(120, 80, default_w, default_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
    );
    let zwin = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        main_events(),
    ) {
        Ok(z) => z,
        Err(e) => {
            eprintln!("{}: failed to create window: {e}", model::APP);
            return 1;
        }
    };
    let win = zwin.window;
    let gc = zwin.gc;
    let depth = zwin.depth;
    let wm_delete = zwin.wm_delete_window;
    window_geom::set_window_title(&conn, win, i18n::tr(model::NAME));
    window_geom::set_wm_class(&conn, win, model::APP, model::APP);

    let mut cur_w = ww.max(min_w);
    let mut cur_h = wh.max(min_h);
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, cur_w, cur_h);

    // XKB-aware connection: the active layout group arrives in the KeyPress state bits.
    let xkb_event = crate::keymap::enable_xkb_text_input(&conn);
    let mut keys = PhysicalKeys::from_connection(&conn);
    crate::keymap::reload(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut st = AppState::new(None);
    if let Some(ov) = theme_override {
        st.theme_choice = ov.clone();
        st.theme_mode = theme_ui::resolve_mode(&ov);
    }

    let mut pal = theme_ui::palette_for(st.theme_mode);
    let mut mouse = (-1i32, -1i32);
    let mut last_table_click: Option<(Instant, String)> = None;

    // Initial zero-flicker paint BEFORE map_window
    render_main(&mut surf, &mut text_eng, &mut st, &pal, mouse, scale);
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);

    let mut locale_watcher = FileWatcher::new(&[i18n::locale_file()]).ok();
    let x_fd = conn.stream().as_raw_fd();

    let mut running = true;
    let mut pending_ev: Option<Event> = None;
    let mut paint = PaintCoalescer::default();
    while running {
        let ev = if let Some(ev) = pending_ev.take() {
            Some(ev)
        } else {
            loop {
                match conn.poll_for_event() {
                    Ok(Some(ev)) => break Some(ev),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                let _ = conn.flush();
                let mut pfds = [
                    libc::pollfd {
                        fd: x_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: locale_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let nfds = if pfds[1].fd >= 0 { 2 } else { 1 };
                // SAFETY: `pfds` points to a valid slice of `pollfd`.
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, -1) };
                if rc < 0 {
                    continue;
                }
                if (pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                    && (pfds[0].revents & libc::POLLIN) == 0
                {
                    break None;
                }
                if nfds == 2 && (pfds[1].revents & libc::POLLIN) != 0 {
                    let changed = locale_watcher
                        .as_mut()
                        .is_some_and(|w| {
                            let c = !w.drain_changes().is_empty();
                            w.arm_all();
                            c
                        });
                    if changed {
                        i18n::reload_active_locale();
                        st.on_locale_changed();
                        window_geom::set_window_title(&conn, win, i18n::tr(model::NAME));
                        render_main(&mut surf, &mut text_eng, &mut st, &pal, mouse, scale);
                        let _ = surf.present(&conn, win, gc, depth);
                    }
                }
            }
        };
        let Some(ev) = ev else {
            break;
        };

        // Check live shell theme changes if theme == "follow"
        if st.theme_cache.refresh() {
            text_eng.reload_smoothing();
            if st.theme_choice == "follow" {
                st.theme_mode = theme_ui::resolve_mode("follow");
            }
            pal = theme_ui::palette_for(st.theme_mode);
        }

        let mut dirty = false;
        let mut do_new_snippet = false;
        let mut do_new_macro = false;
        let mut do_edit_selected = false;
        let mut do_delete_selected = false;
        let mut do_check_conflicts = false;
        let mut do_import = false;
        let mut do_export = false;
        let mut do_about = false;
        let mut do_shortcuts = false;
        let mut do_duplicate = false;
        let mut do_simulate = false;

        match ev {
            Event::Expose(e) if e.window == win && e.count == 0 => {
                dirty = true;
            }
            Event::SelectionRequest(req) => { let _ = clip.handle_selection_request(&conn, &req); }
            Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                // Layout reconfigured (setxkbmap, new keyboard): re-read both key tables.
                keys = PhysicalKeys::from_connection(&conn);
                crate::keymap::reload(&conn);
            }
            ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                keys = PhysicalKeys::from_connection(&conn);
                crate::keymap::reload(&conn);
            }
            Event::SelectionClear(sc_ev) => clip.handle_selection_clear(&sc_ev),
            Event::ClientMessage(cm)
                if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
            {
                running = false;
            }
            Event::ConfigureNotify(cfg) if cfg.window == win => {
                let nw = (cfg.width as u32).max(100);
                let nh = (cfg.height as u32).max(100);
                if nw != cur_w || nh != cur_h {
                    cur_w = nw;
                    cur_h = nh;
                    surf.ensure_size(&conn, cur_w, cur_h);
                    dirty = true;
                }
            }
            Event::ButtonRelease(br) if br.event == win && br.detail == 1 => {
                if st.dragging_splitter || st.sb_drag.take().is_some() {
                    st.dragging_splitter = false;
                    dirty = true;
                }
            }
            Event::MotionNotify(m) if m.event == win => {
                let mx = m.event_x as i32;
                let my = m.event_y as i32;
                mouse = (mx, my);
                if let Some((is_preview, grab)) = st.sb_drag {
                    if is_preview {
                        if let Some(sb) = st.preview_sb {
                            let ns = sb.drag_scroll(my, grab).max(0) as usize;
                            if ns != st.preview_scroll {
                                st.preview_scroll = ns;
                                dirty = true;
                            }
                        }
                    } else if let Some(sb) = st.table_sb {
                        let ns = sb.drag_scroll(my, grab).max(0) as usize;
                        if ns != st.table_scroll {
                            st.table_scroll = ns;
                            dirty = true;
                        }
                    }
                } else {
                    let lay = compute_layout(
                        cur_w as i32,
                        cur_h as i32,
                        st.corrupt_error.is_some(),
                        st.splitter_ratio,
                        scale,
                        &mut text_eng,
                        &st.daemon_btn_text,
                        &st.kind_filter,
                    );
                    if st.dragging_splitter {
                        let top = lay.table_r.y;
                        let bot = lay.preview_card_r.y + lay.preview_card_r.h;
                        let span = (bot - top - lay.splitter_r.h).max(1) as f32;
                        let ratio = ((my - top) as f32 / span).clamp(0.35, 0.85);
                        st.splitter_ratio = ratio;
                        dirty = true;
                    } else {
                        let kind = if lay.splitter_r.contains(mx, my) {
                            CursorKind::ResizeNS
                        } else if lay.search_r.contains(mx, my)
                            || lay.preview_query_r.contains(mx, my)
                            || lay.preview_class_r.contains(mx, my)
                            || lay.preview_title_r.contains(mx, my)
                        {
                            CursorKind::Text
                        } else if lay.watcher_btn.contains(mx, my)
                            || lay.theme_btn.contains(mx, my)
                            || lay.kind_r.contains(mx, my)
                            || lay.new_snip_btn.contains(mx, my)
                            || lay.new_macro_btn.contains(mx, my)
                            || lay.edit_btn.contains(mx, my)
                            || lay.del_btn.contains(mx, my)
                            || lay.conflicts_btn.contains(mx, my)
                            || lay.import_btn.contains(mx, my)
                            || lay.export_btn.contains(mx, my)
                            || lay.sim_btn.contains(mx, my)
                            || (lay.table_body_r.contains(mx, my) && mx < lay.col_x[1])
                        {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        };
                        cursors.set(&conn, win, kind);
                        dirty = true;
                    }
                }
            }
            Event::ButtonPress(bp) if bp.event == win => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                mouse = (mx, my);
                let lay = compute_layout(
                    cur_w as i32,
                    cur_h as i32,
                    st.corrupt_error.is_some(),
                    st.splitter_ratio,
                    scale,
                    &mut text_eng,
                    &st.daemon_btn_text,
                    &st.kind_filter,
                );
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if lay.preview_out_r.contains(mx, my) {
                        if dir < 0 {
                            st.preview_scroll = st.preview_scroll.saturating_add(2);
                        } else {
                            st.preview_scroll = st.preview_scroll.saturating_sub(2);
                        }
                        dirty = true;
                    } else if lay.table_body_r.contains(mx, my) {
                        if dir < 0 {
                            st.table_scroll = st.table_scroll.saturating_add(1);
                        } else {
                            st.table_scroll = st.table_scroll.saturating_sub(1);
                        }
                        dirty = true;
                    }
                } else if bp.detail == 3 && lay.table_body_r.contains(mx, my) {
                    // Right-click context menu on table
                    let row_idx = ((my - lay.table_body_r.y) / lay.row_h.max(1)).max(0) as usize
                        + st.table_scroll;
                    let filtered: Vec<Rule> = st.filtered_rules().into_iter().cloned().collect();
                    if let Some(r) = filtered.get(row_idx) {
                        st.selected_id = Some(r.id().to_string());
                        st.update_preview();
                        render_main(&mut surf, &mut text_eng, &mut st, &pal, mouse, scale);
                        let _ = surf.present(&conn, win, gc, depth);
                    }
                    let has_sel = st.selected_rule().is_some();
                    let items = vec![
                        MenuItem::action("edit", i18n::tr("Edit Rule…")).with_shortcut("Enter").with_enabled(has_sel),
                        MenuItem::action("toggle", i18n::tr("Toggle Enabled")).with_shortcut("Space").with_enabled(has_sel),
                        MenuItem::action("sim", i18n::tr("Simulate Selected")).with_enabled(has_sel),
                        MenuItem::action("dup", i18n::tr("Duplicate Rule")).with_enabled(has_sel),
                        MenuItem::Separator,
                        MenuItem::action("del", i18n::tr("Delete Rule")).with_shortcut("Del").with_danger().with_enabled(has_sel),
                        MenuItem::Separator,
                        MenuItem::action("conflicts", i18n::tr("Check Conflicts")),
                        MenuItem::action("shortcuts", i18n::tr("Keyboard Shortcuts…")),
                        MenuItem::action("about", i18n::tr("About NFUA Macros & Snippets…")).with_shortcut("F1"),
                    ];
                    let (rx, ry) = (bp.root_x as i32, bp.root_y as i32);
                    let mut rep = || {
                        let _ = surf.present(&conn, win, gc, depth);
                    };
                    if let Some(id) = show_context_menu_with_expose(
                        &conn,
                        screen_num,
                        &mut text_eng,
                        &mut icons,
                        &items,
                        rx,
                        ry,
                        scale,
                        None,
                        Some(pal.light),
                        Some(&mut rep),
                    ) {
                        match id.as_str() {
                            "edit" => do_edit_selected = true,
                            "toggle" => {
                                if let Some(sid) = st.selected_id.clone() {
                                    for r in &mut st.rules {
                                        if r.id() == sid {
                                            r.set_enabled(!r.enabled());
                                            break;
                                        }
                                    }
                                    if let Err(e) = st.persist_rules() {
                                        let mut rep2 = || {
                                            let _ = surf.present(&conn, win, gc, depth);
                                        };
                                        editor_ui::show_info_dialog(
                                            editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                            i18n::tr(model::NAME), &e, true, &mut rep2,
                                        );
                                    }
                                    st.refresh_all(false);
                                }
                            }
                            "sim" => do_simulate = true,
                            "dup" => do_duplicate = true,
                            "del" => do_delete_selected = true,
                            "conflicts" => do_check_conflicts = true,
                            "shortcuts" => do_shortcuts = true,
                            "about" => do_about = true,
                            _ => {}
                        }
                    }
                    dirty = true;
                } else if bp.detail == 1 {
                    if let Some((grab, jump)) = st.table_sb.and_then(|sb| sb.on_press(mx, my)) {
                        st.sb_drag = Some((false, grab));
                        if let Some(ns) = jump {
                            st.table_scroll = ns.max(0) as usize;
                        }
                        dirty = true;
                    } else if let Some((grab, jump)) = st.preview_sb.and_then(|sb| sb.on_press(mx, my)) {
                        st.sb_drag = Some((true, grab));
                        if let Some(ns) = jump {
                            st.preview_scroll = ns.max(0) as usize;
                        }
                        dirty = true;
                    } else if lay.splitter_r.contains(mx, my) {
                        st.dragging_splitter = true;
                    } else if lay.watcher_btn.contains(mx, my) && st.daemon_btn_enabled {
                        if daemon::query_status(Duration::from_millis(200)).is_some() {
                            let _ = daemon::stop_daemon(Duration::from_secs(1));
                        } else {
                            let _ = daemon::spawn_daemon_if_needed();
                        }
                        st.update_status_banner();
                        dirty = true;
                    } else if lay.theme_btn.contains(mx, my) {
                        let (ax, ay) = screen_anchor(&conn, root, win, lay.theme_btn);
                        let items = vec![
                            MenuItem::action("follow", i18n::tr("Follow the apps setting")).with_mark(
                                if st.theme_choice == "follow" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("dark", i18n::tr("Dark")).with_mark(
                                if st.theme_choice == "dark" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("light", i18n::tr("Light")).with_mark(
                                if st.theme_choice == "light" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            let _ = surf.present(&conn, win, gc, depth);
                        };
                        if let Some(choice) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text_eng,
                            &mut icons,
                            &items,
                            ax,
                            ay,
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut rep),
                        ) {
                            st.set_theme(&choice);
                            pal = theme_ui::palette_for(st.theme_mode);
                        }
                        mouse = (-1, -1);
                        dirty = true;
                    } else if lay.search_r.contains(mx, my) {
                        st.focus = FocusTarget::Search;
                        st.search_edit.handle_click(lay.search_r, mx, my, &mut text_eng, scale);
                        dirty = true;
                    } else if lay.kind_r.contains(mx, my) {
                        let (ax, ay) = screen_anchor(&conn, root, win, lay.kind_r);
                        let items = vec![
                            MenuItem::action("all", i18n::tr("All Rules")).with_mark(
                                if st.kind_filter == "all" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("snippet", i18n::tr("Snippets Only")).with_mark(
                                if st.kind_filter == "snippet" { MenuMark::Radio } else { MenuMark::None },
                            ),
                            MenuItem::action("macro", i18n::tr("Macros Only")).with_mark(
                                if st.kind_filter == "macro" { MenuMark::Radio } else { MenuMark::None },
                            ),
                        ];
                        let mut rep = || {
                            let _ = surf.present(&conn, win, gc, depth);
                        };
                        if let Some(k) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text_eng,
                            &mut icons,
                            &items,
                            ax,
                            ay,
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut rep),
                        ) {
                            st.kind_filter = k;
                            st.table_scroll = 0;
                        }
                        dirty = true;
                    } else if lay.new_snip_btn.contains(mx, my) {
                        do_new_snippet = true;
                    } else if lay.new_macro_btn.contains(mx, my) {
                        do_new_macro = true;
                    } else if lay.edit_btn.contains(mx, my) && st.selected_rule().is_some() {
                        do_edit_selected = true;
                    } else if lay.del_btn.contains(mx, my) && st.selected_rule().is_some() {
                        do_delete_selected = true;
                    } else if lay.conflicts_btn.contains(mx, my) {
                        do_check_conflicts = true;
                    } else if lay.import_btn.contains(mx, my) {
                        do_import = true;
                    } else if lay.export_btn.contains(mx, my) {
                        do_export = true;
                    } else if lay.sim_btn.contains(mx, my) && st.selected_rule().is_some() {
                        do_simulate = true;
                    } else if lay.preview_query_r.contains(mx, my) {
                        st.focus = FocusTarget::PreviewQuery;
                        if st
                            .preview_query
                            .handle_click(lay.preview_query_r, mx, my, &mut text_eng, scale)
                        {
                            st.update_preview();
                        }
                        dirty = true;
                    } else if lay.preview_class_r.contains(mx, my) {
                        st.focus = FocusTarget::PreviewClass;
                        if st
                            .preview_class
                            .handle_click(lay.preview_class_r, mx, my, &mut text_eng, scale)
                        {
                            st.update_preview();
                        }
                        dirty = true;
                    } else if lay.preview_title_r.contains(mx, my) {
                        st.focus = FocusTarget::PreviewTitle;
                        if st
                            .preview_title
                            .handle_click(lay.preview_title_r, mx, my, &mut text_eng, scale)
                        {
                            st.update_preview();
                        }
                        dirty = true;
                    } else if lay.preview_out_r.contains(mx, my) {
                        st.focus = FocusTarget::PreviewOut;
                        dirty = true;
                    } else if lay.table_body_r.contains(mx, my) {
                        st.focus = FocusTarget::Table;
                        let row_idx = ((my - lay.table_body_r.y) / lay.row_h.max(1)).max(0) as usize
                            + st.table_scroll;
                        let filtered: Vec<Rule> = st.filtered_rules().into_iter().cloned().collect();
                        if let Some(r) = filtered.get(row_idx) {
                            let rid = r.id().to_string();
                            let clicked_checkbox = mx < lay.col_x[1];
                            if clicked_checkbox {
                                for rule in &mut st.rules {
                                    if rule.id() == rid {
                                        rule.set_enabled(!rule.enabled());
                                        break;
                                    }
                                }
                                if let Err(e) = st.persist_rules() {
                                    let mut rep = || {
                                        let _ = surf.present(&conn, win, gc, depth);
                                    };
                                    editor_ui::show_info_dialog(
                                        editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                        i18n::tr(model::NAME), &e, true, &mut rep,
                                    );
                                }
                                st.selected_id = Some(rid);
                                st.refresh_all(false);
                                dirty = true;
                            } else {
                                let dbl = last_table_click
                                    .as_ref()
                                    .map(|(t, id)| {
                                        id == &rid && t.elapsed() < Duration::from_millis(400)
                                    })
                                    .unwrap_or(false);
                                st.selected_id = Some(rid.clone());
                                last_table_click = Some((Instant::now(), rid));
                                st.update_preview();
                                dirty = true;
                                if dbl {
                                    do_edit_selected = true;
                                }
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win => {
                let base = keys.group0_keysym(kp.detail);
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                if base == XK_F1 {
                    do_about = true;
                } else if ctrl && (base == 0x6e || base == 0x4e) {
                    do_new_snippet = true;
                } else if ctrl && (base == 0x6d || base == 0x4d) {
                    do_new_macro = true;
                } else if ctrl && (base == 0x66 || base == 0x46) {
                    st.focus = FocusTarget::Search;
                    dirty = true;
                } else if base == XK_TAB {
                    st.focus = match st.focus {
                        FocusTarget::Table => FocusTarget::Search,
                        FocusTarget::Search => FocusTarget::PreviewQuery,
                        FocusTarget::PreviewQuery => FocusTarget::PreviewClass,
                        FocusTarget::PreviewClass => FocusTarget::PreviewTitle,
                        FocusTarget::PreviewTitle => FocusTarget::Table,
                        FocusTarget::PreviewOut => FocusTarget::Table,
                    };
                    dirty = true;
                } else if base == XK_ESCAPE {
                    st.focus = FocusTarget::Table;
                    dirty = true;
                } else {
                    match st.focus {
                        FocusTarget::Search => {
                            let (used, changed) =
                                st.search_edit.handle_key(&kp, &keys, &conn, win, &mut clip);
                            if changed {
                                st.table_scroll = 0;
                            }
                            if used {
                                dirty = true;
                            }
                        }
                        FocusTarget::PreviewQuery => {
                            let (used, changed) =
                                st.preview_query.handle_key(&kp, &keys, &conn, win, &mut clip);
                            if changed {
                                st.update_preview();
                            }
                            if used {
                                dirty = true;
                            }
                        }
                        FocusTarget::PreviewClass => {
                            let (used, changed) =
                                st.preview_class.handle_key(&kp, &keys, &conn, win, &mut clip);
                            if changed {
                                st.update_preview();
                            }
                            if used {
                                dirty = true;
                            }
                        }
                        FocusTarget::PreviewTitle => {
                            let (used, changed) =
                                st.preview_title.handle_key(&kp, &keys, &conn, win, &mut clip);
                            if changed {
                                st.update_preview();
                            }
                            if used {
                                dirty = true;
                            }
                        }
                        FocusTarget::PreviewOut => {
                            if ctrl && (base == 0x63 || base == 0x43) {
                                clip.set_text(&conn, win, st.preview_lines.join("\n"));
                            } else if base == XK_UP {
                                st.preview_scroll = st.preview_scroll.saturating_sub(1);
                                dirty = true;
                            } else if base == XK_DOWN {
                                st.preview_scroll = st.preview_scroll.saturating_add(1);
                                dirty = true;
                            }
                        }
                        FocusTarget::Table => {
                            let filtered: Vec<String> = st
                                .filtered_rules()
                                .into_iter()
                                .map(|r| r.id().to_string())
                                .collect();
                            match base {
                                XK_UP | XK_DOWN if !filtered.is_empty() => {
                                    let cur = st
                                        .selected_id
                                        .as_deref()
                                        .and_then(|id| filtered.iter().position(|x| x == id));
                                    let nxt = match (cur, base) {
                                        (None, _) => 0,
                                        (Some(i), XK_UP) => i.saturating_sub(1),
                                        (Some(i), _) => (i + 1).min(filtered.len() - 1),
                                    };
                                    st.selected_id = Some(filtered[nxt].clone());
                                    st.update_preview();
                                    dirty = true;
                                }
                                XK_RETURN | 0xff8d if st.selected_rule().is_some() => {
                                    do_edit_selected = true;
                                }
                                XK_DELETE if st.selected_rule().is_some() => {
                                    do_delete_selected = true;
                                }
                                XK_SPACE => {
                                    if let Some(sid) = st.selected_id.clone() {
                                        for r in &mut st.rules {
                                            if r.id() == sid {
                                                r.set_enabled(!r.enabled());
                                                break;
                                            }
                                        }
                                        let _ = st.persist_rules();
                                        st.refresh_all(false);
                                        dirty = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        // Handle deferred modal / menu actions cleanly with uncomposited parent expose repaint
        if do_simulate {
            if let Some(r) = st.selected_rule().cloned() {
                let q = match r {
                    Rule::Snippet(s) => {
                        if s.boundary == "endchar" {
                            format!("{} ", s.trigger)
                        } else {
                            s.trigger
                        }
                    }
                    Rule::Macro(m) => m.hotkey,
                };
                st.preview_query.set_text(q);
                st.update_preview();
                dirty = true;
            }
        }

        if do_duplicate {
            if let Some(r) = st.selected_rule().cloned() {
                let mut dup = r;
                let pref = if dup.kind() == "snippet" { "snip" } else { "macro" };
                let new_id = model::new_id(pref);
                dup.set_id(new_id.clone());
                st.rules.push(dup);
                if st.persist_rules().is_ok() {
                    st.selected_id = Some(new_id);
                    st.refresh_all(true);
                }
                dirty = true;
            }
        }

        if do_new_snippet {
            let kb = st.ensure_kb_loaded();
            let other = st.rules.clone();
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            if let Some(new_r) = editor_ui::show_snippet_dialog(
                &conn,
                screen_num,
                win,
                &mut text_eng,
                &mut icons,
                &pal,
                scale,
                &mut clip,
                None,
                &other,
                &kb,
                &mut rep,
            ) {
                let new_id = new_r.id.clone();
                st.rules.push(Rule::Snippet(new_r));
                if let Err(e) = st.persist_rules() {
                    editor_ui::show_info_dialog(
                        editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                        i18n::tr(model::NAME), &e, true, &mut rep,
                    );
                } else {
                    st.selected_id = Some(new_id);
                    st.refresh_all(true);
                }
            }
            dirty = true;
        }

        if do_new_macro {
            let kb = st.ensure_kb_loaded();
            let other = st.rules.clone();
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            if let Some(new_r) = editor_ui::show_macro_dialog(
                &conn,
                screen_num,
                win,
                &mut text_eng,
                &mut icons,
                &pal,
                scale,
                &mut clip,
                None,
                &other,
                &kb,
                &mut rep,
            ) {
                let new_id = new_r.id.clone();
                st.rules.push(Rule::Macro(new_r));
                if let Err(e) = st.persist_rules() {
                    editor_ui::show_info_dialog(
                        editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                        i18n::tr(model::NAME), &e, true, &mut rep,
                    );
                } else {
                    st.selected_id = Some(new_id);
                    st.refresh_all(true);
                }
            }
            dirty = true;
        }

        if do_edit_selected {
            if let Some(sel) = st.selected_rule().cloned() {
                let kb = st.ensure_kb_loaded();
                let other = st.rules.clone();
                let mut rep = || {
                    let _ = surf.present(&conn, win, gc, depth);
                };
                let edited: Option<Rule> = match sel {
                    Rule::Snippet(ref s) => editor_ui::show_snippet_dialog(
                        &conn, screen_num, win, &mut text_eng, &mut icons, &pal, scale, &mut clip,
                        Some(s), &other, &kb, &mut rep,
                    )
                    .map(Rule::Snippet),
                    Rule::Macro(ref m) => editor_ui::show_macro_dialog(
                        &conn, screen_num, win, &mut text_eng, &mut icons, &pal, scale, &mut clip,
                        Some(m), &other, &kb, &mut rep,
                    )
                    .map(Rule::Macro),
                };
                if let Some(updated) = edited {
                    let uid = updated.id().to_string();
                    for r in &mut st.rules {
                        if r.id() == uid {
                            *r = updated;
                            break;
                        }
                    }
                    if let Err(e) = st.persist_rules() {
                        editor_ui::show_info_dialog(
                            editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                            i18n::tr(model::NAME), &e, true, &mut rep,
                        );
                    } else {
                        st.refresh_all(true);
                    }
                }
                dirty = true;
            }
        }

        if do_delete_selected {
            if let Some(sel) = st.selected_rule().cloned() {
                let mut rep = || {
                    let _ = surf.present(&conn, win, gc, depth);
                };
                let (ok, why) = gate::writes_allowed(None, false);
                if !ok {
                    editor_ui::show_info_dialog(
                        editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                        i18n::tr(model::NAME), &why, true, &mut rep,
                    );
                } else {
                    let heading = if i18n::current_locale() == "en" {
                        format!("Delete {} '{}'?", sel.kind(), sel.name())
                    } else {
                        let k = i18n::tr(if sel.kind() == "snippet" {
                            "Snippet"
                        } else {
                            "Macro"
                        });
                        format!("{} {} '{}'?", i18n::tr("Delete"), k, sel.name())
                    };
                    let confirmed = dialogs::show_confirm_dialog(
                        &conn,
                        screen_num,
                        win,
                        &mut text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: i18n::tr(model::NAME),
                            heading: &heading,
                            body: i18n::tr("This rule will be removed from rules.json."),
                            confirm_label: i18n::tr("Delete"),
                            cancel_label: i18n::tr("Cancel"),
                            danger: true,
                        },
                        &mut rep,
                    );
                    if confirmed {
                        let del_id = sel.id().to_string();
                        st.rules.retain(|r| r.id() != del_id);
                        st.selected_id = None;
                        if let Err(e) = st.persist_rules() {
                            editor_ui::show_info_dialog(
                                editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                i18n::tr(model::NAME), &e, true, &mut rep,
                            );
                        } else {
                            st.refresh_all(true);
                        }
                    }
                }
                dirty = true;
            }
        }

        if do_check_conflicts {
            let kb = st.ensure_kb_loaded();
            st.conflict_report = conflicts::check_conflicts(&st.rules, Some(&kb));
            render_main(&mut surf, &mut text_eng, &mut st, &pal, mouse, scale);
            let _ = surf.present(&conn, win, gc, depth);
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            if st.conflict_report.count == 0 {
                editor_ui::show_info_dialog(
                    editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                    i18n::tr(model::NAME),
                    i18n::tr("No conflicts detected across snippets, macros, or Key Binder."),
                    false,
                    &mut rep,
                );
            } else {
                let hdr = if i18n::current_locale() == "en" {
                    format!("Found {} conflict(s):", st.conflict_report.count)
                } else {
                    format!("{}: {}", i18n::tr("Conflict"), st.conflict_report.count)
                };
                let mut lines = vec![hdr];
                for c in st.conflict_report.conflicts.iter().take(15) {
                    let sev = i18n::tr_dyn(c.severity.as_str());
                    lines.push(format!("• [{sev}] {}: {}", c.rule_name, c.message));
                }
                editor_ui::show_info_dialog(
                    editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                    i18n::tr(model::NAME),
                    &lines.join("\n"),
                    true,
                    &mut rep,
                );
            }
            dirty = true;
        }

        if do_import {
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            let (ok, why) = gate::writes_allowed(None, false);
            if !ok {
                editor_ui::show_info_dialog(
                    editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                    i18n::tr(model::NAME), &why, true, &mut rep,
                );
            } else if let Some(path_str) = editor_ui::show_text_prompt(
                editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                &mut clip,
                i18n::tr("Import Rules JSON"),
                i18n::tr("Path to rules JSON file to import:"),
                "",
                &mut rep,
            ) {
                let trimmed = path_str.trim();
                if !trimmed.is_empty() {
                    let src_path = store::expand_user_path(trimmed);
                    match store::parse_import_file(&src_path) {
                        Ok(imported) => {
                            let cmds = model::collect_imported_commands(&imported);
                            let conflicts = store::find_id_conflicts(&st.rules, &imported);
                            let macro_count = imported.iter().filter(|r| r.kind() == "macro").count();
                            let snip_count = imported.len().saturating_sub(macro_count);

                            let mut proceeded = true;
                            if !cmds.is_empty() || macro_count > 0 {
                                let mut lines = vec![if i18n::current_locale() == "en" {
                                    format!(
                                        "Ready to import {macro_count} macro(s) and {snip_count} snippet(s). Imported macros start disabled until you review and enable them."
                                    )
                                } else {
                                    format!(
                                        "{}: {macro_count} / {snip_count} ({})",
                                        i18n::tr("Import Rules JSON"),
                                        i18n::tr("Disabled")
                                    )
                                }];
                                if !cmds.is_empty() {
                                    lines.push(String::new());
                                    lines.push(i18n::tr("Commands in imported rules (review before enabling):").to_string());
                                    for c in cmds.iter().take(6) {
                                        let shown_cmd: String = c.command.chars().take(120).collect();
                                        lines.push(format!("• {} [{}]: {shown_cmd}", c.rule_name, c.step_kind));
                                    }
                                    if cmds.len() > 6 {
                                        lines.push(format!("… +{} more", cmds.len() - 6));
                                    }
                                }
                                let heading = if !cmds.is_empty() {
                                    i18n::tr("Review imported commands")
                                } else {
                                    i18n::tr("Import macros disabled?")
                                };
                                proceeded = dialogs::show_confirm_dialog(
                                    &conn,
                                    screen_num,
                                    win,
                                    &mut text_eng,
                                    scale,
                                    pal.light,
                                    &ConfirmOpts {
                                        title: i18n::tr(model::NAME),
                                        heading,
                                        body: &lines.join("\n"),
                                        confirm_label: i18n::tr("Import"),
                                        cancel_label: i18n::tr("Cancel"),
                                        danger: !cmds.is_empty(),
                                    },
                                    &mut rep,
                                );
                            }

                            if proceeded {
                                let mut overwrite_conflicts = false;
                                if !conflicts.is_empty() {
                                    let preview: Vec<String> = conflicts
                                        .iter()
                                        .take(6)
                                        .map(|(id, name)| {
                                            format!("• {} ({id})", model::sanitize_command_display(name))
                                        })
                                        .collect();
                                    let extra = if conflicts.len() > 6 {
                                        format!("\n… +{} more", conflicts.len() - 6)
                                    } else {
                                        String::new()
                                    };
                                    let body = if i18n::current_locale() == "en" {
                                        format!(
                                            "{} existing rule(s) have the same ID:\n{}{extra}\n\nReplace them with the imported rules, or keep your existing rules?",
                                            conflicts.len(),
                                            preview.join("\n")
                                        )
                                    } else {
                                        format!(
                                            "{}: {}\n{}{extra}",
                                            i18n::tr("Conflict"),
                                            conflicts.len(),
                                            preview.join("\n")
                                        )
                                    };
                                    overwrite_conflicts = dialogs::show_confirm_dialog(
                                        &conn,
                                        screen_num,
                                        win,
                                        &mut text_eng,
                                        scale,
                                        pal.light,
                                        &ConfirmOpts {
                                            title: i18n::tr(model::NAME),
                                            heading: i18n::tr("Overwrite existing rules?"),
                                            body: &body,
                                            confirm_label: i18n::tr("Overwrite"),
                                            cancel_label: i18n::tr("Keep Existing"),
                                            danger: true,
                                        },
                                        &mut rep,
                                    );
                                }

                                match store::import_file_with_policy(
                                    &src_path,
                                    None,
                                    false,
                                    overwrite_conflicts,
                                    false,
                                    None,
                                ) {
                                    Ok((merged, summary)) => {
                                        st.rules = merged;
                                        let _ = daemon::reload_daemon(Duration::from_millis(300));
                                        st.refresh_all(true);
                                        let msg = if i18n::current_locale() == "en" {
                                            format!(
                                                "Imported rules: {} added, {} updated, {} kept unchanged ({} total).\nImported macros are disabled until enabled.",
                                                summary.added, summary.updated, summary.skipped, summary.total
                                            )
                                        } else {
                                            format!(
                                                "{}: +{} / {} / ={} ({})",
                                                i18n::tr("Done"),
                                                summary.added,
                                                summary.updated,
                                                summary.skipped,
                                                summary.total
                                            )
                                        };
                                        editor_ui::show_info_dialog(
                                            editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                            i18n::tr(model::NAME), &msg, false, &mut rep,
                                        );
                                    }
                                    Err(e) => {
                                        let msg = if i18n::current_locale() == "en" {
                                            format!("Import failed:\n{e}")
                                        } else {
                                            format!("{}:\n{e}", i18n::tr("Error"))
                                        };
                                        editor_ui::show_info_dialog(
                                            editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                            i18n::tr(model::NAME), &msg, true, &mut rep,
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let msg = if i18n::current_locale() == "en" {
                                format!("Import failed:\n{e}")
                            } else {
                                format!("{}:\n{e}", i18n::tr("Error"))
                            };
                            editor_ui::show_info_dialog(
                                editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                i18n::tr(model::NAME), &msg, true, &mut rep,
                            );
                        }
                    }
                }
            }
            dirty = true;
        }

        if do_export {
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            let home = nfua_common_rs::paths::home_dir();
            let docs = home.join("Documents");
            let default_exp = if docs.is_dir() { docs } else { home }
                .join("nfua-macros-export.json")
                .to_string_lossy()
                .into_owned();
            if let Some(path_str) = editor_ui::show_text_prompt(
                editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                &mut clip,
                i18n::tr("Export Rules JSON"),
                i18n::tr("Destination path for exported rules JSON bundle:"),
                &default_exp,
                &mut rep,
            ) {
                let trimmed = path_str.trim();
                let dest = store::expand_user_path(trimmed);
                if trimmed.is_empty() {
                    // Empty path: nothing to do.
                } else if let Err(why) = gate::export_target_allowed(&dest, None) {
                    editor_ui::show_info_dialog(
                        editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                        i18n::tr(model::NAME), &why, true, &mut rep,
                    );
                } else {
                    match store::export_bundle(&st.rules, &dest) {
                        Ok(_) => {
                            let msg = if i18n::current_locale() == "en" {
                                format!(
                                    "Exported {} rule(s) to {}.",
                                    st.rules.len(),
                                    dest.display()
                                )
                            } else {
                                format!(
                                    "{}: {} ({})",
                                    i18n::tr("Exported JSON ✓"),
                                    st.rules.len(),
                                    dest.display()
                                )
                            };
                            editor_ui::show_info_dialog(
                                editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                i18n::tr(model::NAME), &msg, false, &mut rep,
                            );
                        }
                        Err(e) => {
                            let msg = if i18n::current_locale() == "en" {
                                format!("Export failed:\n{e}")
                            } else {
                                format!("{}:\n{e}", i18n::tr("Error"))
                            };
                            editor_ui::show_info_dialog(
                                editor_ui::ModalHost { conn: &conn, screen_num, parent: win, text_eng: &mut text_eng, pal: &pal, scale },
                                i18n::tr(model::NAME), &msg, true, &mut rep,
                            );
                        }
                    }
                }
            }
            dirty = true;
        }

        if do_about {
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            show_about(&conn, screen_num, win, &mut text_eng, scale, pal.light, &mut rep);
            dirty = true;
        }

        if do_shortcuts {
            let mut rep = || {
                let _ = surf.present(&conn, win, gc, depth);
            };
            show_shortcuts(&conn, screen_num, win, &mut text_eng, scale, pal.light, &mut rep);
            dirty = true;
        }

        // Handle every queued event (fast typing, key repeat, motion bursts) before one repaint:
        // a full 200% repaint per key made the text fields lag ~1 s behind 20 quick keys.
        if paint.settle(&conn, dirty, &mut pending_ev) {
            render_main(&mut surf, &mut text_eng, &mut st, &pal, mouse, scale);
            let _ = surf.present(&conn, win, gc, depth);
        }
    }

    // Persist outer window geometry cleanly on exit
    if let Some(ref gs) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
            let maxd = window_geom::is_maximized(&conn, win);
            let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    0
}

#[cfg(test)]
mod paint_coalescer_tests {
    use super::PaintCoalescer;

    #[test]
    fn burst_of_dirty_events_paints_once_at_the_end() {
        let mut p = PaintCoalescer::default();
        // 20 queued key presses: only the last one (queue empty) paints.
        let mut paints = 0;
        for i in 0..20 {
            if p.should_paint(true, i < 19) {
                paints += 1;
            }
        }
        assert_eq!(paints, 1);
        assert!(!p.owed());
    }

    #[test]
    fn deferred_paint_survives_a_trailing_clean_event() {
        let mut p = PaintCoalescer::default();
        assert!(!p.should_paint(true, true));
        assert!(p.owed());
        // The next event changes nothing, but the owed paint still happens once the queue drains.
        assert!(p.should_paint(false, false));
        assert!(!p.should_paint(false, false));
    }

    #[test]
    fn single_event_paints_immediately() {
        let mut p = PaintCoalescer::default();
        assert!(p.should_paint(true, false));
        assert!(!p.should_paint(false, false));
    }
}

#[cfg(test)]
mod i18n_layout_tests {
    use super::*;

    #[test]
    fn main_window_layout_no_overlap_en_uk_de() {
        let _i18n_guard = crate::TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = i18n::current_locale();
        let mut text_eng = TextEngine::new(None).expect("text engine");

        for loc in ["en", "uk", "de"] {
            let _ = i18n::set_active_locale(loc);
            let mut st = AppState::new(Some(Vec::new()));
            st.on_locale_changed();
            if loc == "uk" {
                assert_eq!(i18n::tr(model::NAME), "Макроси та сніпети NFUA");
            } else if loc == "en" {
                assert_eq!(i18n::tr(model::NAME), model::NAME);
            } else {
                assert!(!i18n::tr(model::NAME).is_empty());
            }
            for (lw, lh) in [(1040, 700), (780, 520)] {
                let scale = 2.0;
                let w = sc(lw as f32, scale);
                let h = sc(lh as f32, scale);
                let lay = compute_layout(
                    w,
                    h,
                    true,
                    st.splitter_ratio,
                    scale,
                    &mut text_eng,
                    &st.daemon_btn_text,
                    &st.kind_filter,
                );
                // Banner controls stay inside banner and don't overlap each other.
                assert!(lay.watcher_btn.x + lay.watcher_btn.w < lay.theme_btn.x, "loc {loc} {lw}");
                assert!(
                    lay.theme_btn.x + lay.theme_btn.w <= lay.banner_r.x + lay.banner_r.w,
                    "loc {loc} {lw}"
                );
                // Toolbar buttons stay within inner width and do not overlap search.
                assert!(lay.search_r.w >= sc(95.0, scale), "loc {loc} {lw} search_w={}", lay.search_r.w);
                assert!(
                    lay.export_btn.x + lay.export_btn.w <= lay.banner_r.x + lay.banner_r.w + 2,
                    "loc {loc} {lw}"
                );
                assert!(lay.table_r.y >= lay.export_btn.y + lay.export_btn.h, "loc {loc} {lw}");
                // Columns monotonically increase and fit within table_hdr_r.
                for ci in 0..6 {
                    assert!(lay.col_x[ci] < lay.col_x[ci + 1], "loc {loc} {lw} col {ci}");
                }
                assert_eq!(lay.col_x[6], lay.table_hdr_r.x + lay.table_hdr_r.w);
                // Preview bar inputs stay inside preview card and never overlap Simulate button or output pane.
                assert!(
                    lay.preview_title_r.x + lay.preview_title_r.w < lay.sim_btn.x,
                    "loc {loc} {lw}"
                );
                assert!(
                    lay.sim_btn.x + lay.sim_btn.w <= lay.preview_card_r.x + lay.preview_card_r.w,
                    "loc {loc} {lw}"
                );
                assert!(lay.preview_out_r.y > lay.sim_btn.y + lay.sim_btn.h, "loc {loc} {lw}");
                assert!(lay.preview_out_r.h >= sc(36.0, scale), "loc {loc} {lw}");
            }
        }
        let _ = i18n::set_active_locale(prev);
    }
}
