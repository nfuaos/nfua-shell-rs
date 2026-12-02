//! Native 3-Tab Folder Options modal dialog (`General`, `View`, `Search`).
//!
//! 1:1 feature parity with NFUA Explorer Folder Options:
//! - General: Open to (My PC / Quick access), Browse folders (same vs new window),
//!   Double-click empty space to go up, Restore previous tabs at launch, Clear history.
//! - View: Apply to Folders, Reset Folders, Hidden files radio pair, Show file extensions,
//!   Folders first, Folder previews, Confirm Recycle Bin delete, Navigation pane, Hide empty drives.
//! - Search: Use `nfua-searchd` index, Search inside file contents, Show hidden/system files in search.

use std::time::Duration;

use nfua_common_rs::shm_surface::{PhysicalKeys, XK_ESCAPE, XK_RETURN};
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::dialogs_ui::{
    draw_button, draw_checkbox, draw_radio, draw_tab_strip, draw_text_top, hit_rect, sp, ModalWin,
};
use crate::theme_pal::ExplorerPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionsTab {
    General = 0,
    View = 1,
    Search = 2,
}

impl OptionsTab {
    pub fn from_str(word: &str) -> Self {
        match word.trim().to_ascii_lowercase().as_str() {
            "view" | "2" => Self::View,
            "search" | "3" => Self::Search,
            _ => Self::General,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::View,
            2 => Self::Search,
            _ => Self::General,
        }
    }
}

/// Complete snapshot of all Folder Options settings across General, View, and Search tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderOptionsValues {
    // General
    pub open_to: String, // "this_pc" | "quick_access"
    pub open_new_window: bool,
    pub double_click_up: bool,
    pub restore_session: bool,
    // View
    pub show_hidden: bool,
    pub show_ext: bool,
    pub folders_first: bool,
    pub folder_previews: bool,
    pub confirm_trash: bool,
    pub nav_visible: bool,
    pub hide_empty_drives: bool,
    // Search
    pub index_search: bool,
    pub search_contents: bool,
    pub search_hidden: bool,
}

impl Default for FolderOptionsValues {
    fn default() -> Self {
        Self {
            open_to: "this_pc".to_string(),
            open_new_window: false,
            double_click_up: true,
            restore_session: false,
            show_hidden: false,
            show_ext: true,
            folders_first: true,
            folder_previews: true,
            confirm_trash: true,
            nav_visible: true,
            hide_empty_drives: false,
            index_search: true,
            search_contents: false,
            search_hidden: false,
        }
    }
}

impl FolderOptionsValues {
    pub fn restore_tab_defaults(&mut self, tab: OptionsTab) {
        let d = Self::default();
        match tab {
            OptionsTab::General => {
                self.open_to = d.open_to;
                self.open_new_window = d.open_new_window;
                self.double_click_up = d.double_click_up;
                self.restore_session = d.restore_session;
            }
            OptionsTab::View => {
                self.show_hidden = d.show_hidden;
                self.show_ext = d.show_ext;
                self.folders_first = d.folders_first;
                self.folder_previews = d.folder_previews;
                self.confirm_trash = d.confirm_trash;
                self.nav_visible = d.nav_visible;
                self.hide_empty_drives = d.hide_empty_drives;
            }
            OptionsTab::Search => {
                self.index_search = d.index_search;
                self.search_contents = d.search_contents;
                self.search_hidden = d.search_hidden;
            }
        }
    }

    #[allow(dead_code)]
    pub fn changed_keys(&self, base: &Self) -> Vec<(&'static str, Value)> {
        let mut out = Vec::new();
        if self.open_to != base.open_to {
            out.push(("open_to", json!(self.open_to)));
        }
        if self.open_new_window != base.open_new_window {
            out.push(("open_new_window", json!(self.open_new_window)));
        }
        if self.double_click_up != base.double_click_up {
            out.push(("double_click_up", json!(self.double_click_up)));
        }
        if self.restore_session != base.restore_session {
            out.push(("restore_session", json!(self.restore_session)));
        }
        if self.show_hidden != base.show_hidden {
            out.push(("show_hidden", json!(self.show_hidden)));
        }
        if self.show_ext != base.show_ext {
            out.push(("show_ext", json!(self.show_ext)));
        }
        if self.folders_first != base.folders_first {
            out.push(("folders_first", json!(self.folders_first)));
        }
        if self.folder_previews != base.folder_previews {
            out.push(("folder_previews", json!(self.folder_previews)));
        }
        if self.confirm_trash != base.confirm_trash {
            out.push(("confirm_trash", json!(self.confirm_trash)));
        }
        if self.nav_visible != base.nav_visible {
            out.push(("nav_visible", json!(self.nav_visible)));
        }
        if self.hide_empty_drives != base.hide_empty_drives {
            out.push(("hide_empty_drives", json!(self.hide_empty_drives)));
        }
        if self.index_search != base.index_search {
            out.push(("index_search", json!(self.index_search)));
        }
        if self.search_contents != base.search_contents {
            out.push(("search_contents", json!(self.search_contents)));
        }
        if self.search_hidden != base.search_hidden {
            out.push(("search_hidden", json!(self.search_hidden)));
        }
        out
    }

    pub fn has_changes(&self, base: &Self) -> bool {
        self != base
    }

    pub fn to_config_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("open_to".into(), json!(self.open_to));
        m.insert("open_new_window".into(), json!(self.open_new_window));
        m.insert("double_click_up".into(), json!(self.double_click_up));
        m.insert("restore_session".into(), json!(self.restore_session));
        m.insert("show_hidden".into(), json!(self.show_hidden));
        m.insert("show_ext".into(), json!(self.show_ext));
        m.insert("folders_first".into(), json!(self.folders_first));
        m.insert("folder_previews".into(), json!(self.folder_previews));
        m.insert("confirm_trash".into(), json!(self.confirm_trash));
        m.insert("nav_visible".into(), json!(self.nav_visible));
        m.insert("hide_empty_drives".into(), json!(self.hide_empty_drives));
        m.insert("index_search".into(), json!(self.index_search));
        m.insert("search_contents".into(), json!(self.search_contents));
        m.insert("search_hidden".into(), json!(self.search_hidden));
        m
    }

    #[allow(dead_code)]
    pub fn from_config_map(map: &Map<String, Value>) -> Self {
        let d = Self::default();
        let b = |k: &str, def: bool| map.get(k).and_then(Value::as_bool).unwrap_or(def);
        let open_to = match map.get("open_to").and_then(Value::as_str) {
            Some("quick_access") => "quick_access".to_string(),
            _ => "this_pc".to_string(),
        };
        Self {
            open_to,
            open_new_window: b("open_new_window", d.open_new_window),
            double_click_up: b("double_click_up", d.double_click_up),
            restore_session: b("restore_session", d.restore_session),
            show_hidden: b("show_hidden", d.show_hidden),
            show_ext: b("show_ext", d.show_ext),
            folders_first: b("folders_first", d.folders_first),
            folder_previews: b("folder_previews", d.folder_previews),
            confirm_trash: b("confirm_trash", d.confirm_trash),
            nav_visible: b("nav_visible", d.nav_visible),
            hide_empty_drives: b("hide_empty_drives", d.hide_empty_drives),
            index_search: b("index_search", d.index_search),
            search_contents: b("search_contents", d.search_contents),
            search_hidden: b("search_hidden", d.search_hidden),
        }
    }
}

#[derive(Debug, Default)]
pub struct FolderOptionsOutcome {
    pub applied_values: Option<FolderOptionsValues>,
    pub cleared_history: bool,
    pub applied_to_folders: bool,
    pub reset_folders: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show_folder_options_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    initial: FolderOptionsValues,
    initial_tab: OptionsTab,
    can_apply_to_folders: bool,
    on_apply: &mut dyn FnMut(&FolderOptionsValues),
    on_clear_history: &mut dyn FnMut(),
    on_apply_to_folders: &mut dyn FnMut(),
    on_reset_folders: &mut dyn FnMut(),
    repaint_parent: &mut dyn FnMut(),
) -> FolderOptionsOutcome {
    let mut outcome = FolderOptionsOutcome::default();
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, "Folder Options", 460, 520, scale) else {
        return outcome;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut active_tab = initial_tab as usize;
    let mut base = initial.clone();
    let mut cur = initial;
    let mut history_cleared = false;
    let mut status_msg = String::new();
    let mut hover_id: i32 = -1;
    let mut need_draw = true;
    let mut mapped = false;

    let tab_labels = ["General", "View", "Search"];

    #[derive(Default)]
    struct OptHit {
        id: i32,
        r: (i32, i32, i32, i32),
    }

    let mut hits: Vec<OptHit> = Vec::new();
    let mut tab_rects: Vec<(i32, i32, i32, i32)> = Vec::new();

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let tab_y = sp(8, scale);
        let tab_h = sp(28, scale);
        let body_x = pad;
        let body_y = tab_y + tab_h;
        let body_w = w - pad * 2;
        let body_h = h - body_y - sp(48, scale);
        let btn_w = sp(80, scale);
        let btn_h = sp(26, scale);
        let btn_y = h - sp(38, scale);
        let apply_r = (w - pad - btn_w, btn_y, btn_w, btn_h);
        let cancel_r = (apply_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);

        let dirty = cur.has_changes(&base);

        if need_draw {
            need_draw = false;
            hits.clear();
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            tab_rects = draw_tab_strip(&mut dlg.surf, text, pal, &tab_labels, active_tab, body_x, tab_y, body_w, tab_h, scale);
            dlg.surf.fill_rect(body_x, body_y + body_h, body_w, t1, pal.rule);

            let px = body_x + sp(4, scale);
            let pw = body_w - sp(8, scale);
            let mut y = body_y + sp(14, scale);
            let row_h = sp(24, scale);
            let cb_off = sp(5, scale);
            let lbl_off = sp(22, scale);

            let draw_section = |surf: &mut nfua_common_rs::shm_surface::ShmSurface,
                                    te: &mut TextEngine,
                                    title: &str,
                                    yy: &mut i32| {
                draw_text_top(surf, te, title, px, *yy, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
                *yy += sp(20, scale);
                surf.fill_rect(px, *yy - sp(3, scale), pw, t1, pal.rule);
                *yy += sp(6, scale);
            };

            match OptionsTab::from_index(active_tab) {
                OptionsTab::General => {
                    draw_section(&mut dlg.surf, text, "Open File Explorer to", &mut y);
                    for (id, val, lbl) in [
                        (101, "this_pc", "My PC"),
                        (102, "quick_access", "Quick access"),
                    ] {
                        let r = (px, y, pw, row_h);
                        if hover_id == id {
                            dlg.surf.fill_rect(r.0, r.1, r.2, r.3, pal.hover);
                        }
                        draw_radio(&mut dlg.surf, pal, px + sp(4, scale), y + cb_off, cur.open_to == val, scale);
                        draw_text_top(&mut dlg.surf, text, lbl, px + lbl_off, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        hits.push(OptHit { id, r });
                        y += row_h;
                    }
                    y += sp(10, scale);

                    draw_section(&mut dlg.surf, text, "Browse folders", &mut y);
                    for (id, new_win, lbl) in [
                        (103, false, "Open each folder in the same window"),
                        (104, true, "Open each folder in its own window"),
                    ] {
                        let r = (px, y, pw, row_h);
                        if hover_id == id {
                            dlg.surf.fill_rect(r.0, r.1, r.2, r.3, pal.hover);
                        }
                        draw_radio(&mut dlg.surf, pal, px + sp(4, scale), y + cb_off, cur.open_new_window == new_win, scale);
                        draw_text_top(&mut dlg.surf, text, lbl, px + lbl_off, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        hits.push(OptHit { id, r });
                        y += row_h;
                    }
                    y += sp(10, scale);

                    draw_section(&mut dlg.surf, text, "Mouse & Tabs", &mut y);
                    for (id, checked, lbl) in [
                        (105, cur.double_click_up, "Double-click empty space to go up a folder"),
                        (106, cur.restore_session, "Restore previous folder tabs at launch"),
                    ] {
                        let r = (px, y, pw, row_h);
                        if hover_id == id {
                            dlg.surf.fill_rect(r.0, r.1, r.2, r.3, pal.hover);
                        }
                        draw_checkbox(&mut dlg.surf, pal, px + sp(4, scale), y + cb_off, checked, scale);
                        draw_text_top(&mut dlg.surf, text, lbl, px + lbl_off, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        hits.push(OptHit { id, r });
                        y += row_h;
                    }
                    y += sp(10, scale);

                    draw_section(&mut dlg.surf, text, "Privacy", &mut y);
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        "Clear recent files and address bar history",
                        px + sp(4, scale),
                        y + sp(5, scale),
                        px + pw - sp(92, scale),
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    let clr_r = (px + pw - sp(82, scale), y, sp(82, scale), sp(26, scale));
                    draw_button(
                        &mut dlg.surf,
                        text,
                        pal,
                        clr_r.0,
                        clr_r.1,
                        clr_r.2,
                        clr_r.3,
                        if history_cleared { "Cleared" } else { "Clear" },
                        hover_id == 107,
                        false,
                        !history_cleared,
                        scale,
                    );
                    hits.push(OptHit { id: 107, r: clr_r });
                }
                OptionsTab::View => {
                    draw_section(&mut dlg.surf, text, "Folder views", &mut y);
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        "Apply the current folder view to all folders, or reset saved views.",
                        px + sp(2, scale),
                        y,
                        px + pw,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                    y += sp(22, scale);
                    let fw = sp(132, scale);
                    let rw = sp(116, scale);
                    let af_r = (px + pw - fw - rw - sp(8, scale), y, fw, sp(26, scale));
                    let rf_r = (px + pw - rw, y, rw, sp(26, scale));
                    draw_button(
                        &mut dlg.surf,
                        text,
                        pal,
                        af_r.0,
                        af_r.1,
                        af_r.2,
                        af_r.3,
                        "Apply to Folders",
                        hover_id == 201,
                        false,
                        can_apply_to_folders,
                        scale,
                    );
                    draw_button(
                        &mut dlg.surf,
                        text,
                        pal,
                        rf_r.0,
                        rf_r.1,
                        rf_r.2,
                        rf_r.3,
                        "Reset Folders",
                        hover_id == 202,
                        false,
                        true,
                        scale,
                    );
                    hits.push(OptHit { id: 201, r: af_r });
                    hits.push(OptHit { id: 202, r: rf_r });
                    y += sp(36, scale);

                    draw_section(&mut dlg.surf, text, "Advanced settings", &mut y);
                    for (id, val, lbl) in [
                        (203, false, "Don't show hidden files, folders, or drives"),
                        (204, true, "Show hidden files, folders, and drives"),
                    ] {
                        let r = (px, y, pw, row_h);
                        if hover_id == id {
                            dlg.surf.fill_rect(r.0, r.1, r.2, r.3, pal.hover);
                        }
                        draw_radio(&mut dlg.surf, pal, px + sp(4, scale), y + cb_off, cur.show_hidden == val, scale);
                        draw_text_top(&mut dlg.surf, text, lbl, px + lbl_off, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        hits.push(OptHit { id, r });
                        y += row_h;
                    }
                    y += sp(4, scale);
                    for (id, checked, lbl) in [
                        (205, cur.show_ext, "Show file name extensions"),
                        (206, cur.folders_first, "Keep folders on top when sorting"),
                        (207, cur.folder_previews, "Show folder content previews on icons"),
                        (208, cur.confirm_trash, "Confirm before moving items to Recycle Bin"),
                        (209, cur.nav_visible, "Show navigation pane"),
                        (210, cur.hide_empty_drives, "Hide empty drives"),
                    ] {
                        let r = (px, y, pw, row_h);
                        if hover_id == id {
                            dlg.surf.fill_rect(r.0, r.1, r.2, r.3, pal.hover);
                        }
                        draw_checkbox(&mut dlg.surf, pal, px + sp(4, scale), y + cb_off, checked, scale);
                        draw_text_top(&mut dlg.surf, text, lbl, px + lbl_off, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        hits.push(OptHit { id, r });
                        y += row_h;
                    }
                }
                OptionsTab::Search => {
                    draw_section(&mut dlg.surf, text, "How to search", &mut y);
                    for (id, checked, lbl) in [
                        (301, cur.index_search, "Use nfua-searchd index when searching"),
                        (302, cur.search_contents, "Search inside file contents (plain text files)"),
                        (303, cur.search_hidden, "Show hidden and system files in search results"),
                    ] {
                        let r = (px, y, pw, row_h);
                        if hover_id == id {
                            dlg.surf.fill_rect(r.0, r.1, r.2, r.3, pal.hover);
                        }
                        draw_checkbox(&mut dlg.surf, pal, px + sp(4, scale), y + cb_off, checked, scale);
                        draw_text_top(&mut dlg.surf, text, lbl, px + lbl_off, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        hits.push(OptHit { id, r });
                        y += row_h;
                    }
                }
            }

            // Restore Defaults button at bottom-right of tab body
            let rd_w = sp(128, scale);
            let rd_r = (px + pw - rd_w, body_y + body_h - sp(36, scale), rd_w, sp(26, scale));
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                rd_r.0,
                rd_r.1,
                rd_r.2,
                rd_r.3,
                "Restore Defaults",
                hover_id == 90,
                false,
                true,
                scale,
            );
            hits.push(OptHit { id: 90, r: rd_r });

            if !status_msg.is_empty() {
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &status_msg,
                    px,
                    body_y + body_h - sp(30, scale),
                    rd_r.0 - sp(8, scale),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.accent,
                );
            }

            // OK / Cancel / Apply bottom bar
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, "OK", hover_id == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, "Cancel", hover_id == 2, false, true, scale);
            draw_button(&mut dlg.surf, text, pal, apply_r.0, apply_r.1, apply_r.2, apply_r.3, "Apply", hover_id == 3, false, dirty, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        match conn.poll_for_event() {
            Ok(Some(ev)) => match ev {
                Event::Expose(e) if e.window == dlg.win => need_draw = true,
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    return outcome;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else if hit_rect(mx, my, apply_r) {
                        3
                    } else {
                        hits.iter().find(|h| hit_rect(mx, my, h.r)).map(|h| h.id).unwrap_or(-1)
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == dlg.win && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    for (i, &tr) in tab_rects.iter().enumerate() {
                        if hit_rect(mx, my, tr) {
                            active_tab = i;
                            status_msg.clear();
                            need_draw = true;
                        }
                    }
                    if hit_rect(mx, my, ok_r) {
                        if cur.has_changes(&base) {
                            on_apply(&cur);
                            outcome.applied_values = Some(cur.clone());
                        }
                        return outcome;
                    } else if hit_rect(mx, my, cancel_r) {
                        return outcome;
                    } else if hit_rect(mx, my, apply_r) && dirty {
                        on_apply(&cur);
                        base = cur.clone();
                        outcome.applied_values = Some(cur.clone());
                        status_msg = "Settings applied.".into();
                        repaint_parent();
                        need_draw = true;
                    } else if let Some(h) = hits.iter().find(|h| hit_rect(mx, my, h.r)) {
                        match h.id {
                            101 => cur.open_to = "this_pc".into(),
                            102 => cur.open_to = "quick_access".into(),
                            103 => cur.open_new_window = false,
                            104 => cur.open_new_window = true,
                            105 => cur.double_click_up = !cur.double_click_up,
                            106 => cur.restore_session = !cur.restore_session,
                            107 if !history_cleared => {
                                on_clear_history();
                                history_cleared = true;
                                outcome.cleared_history = true;
                                status_msg = "Explorer history cleared.".into();
                            }
                            201 if can_apply_to_folders => {
                                on_apply_to_folders();
                                outcome.applied_to_folders = true;
                                status_msg = "Applied current view to all folders.".into();
                            }
                            202 => {
                                on_reset_folders();
                                outcome.reset_folders = true;
                                status_msg = "Remembered folder views reset.".into();
                            }
                            203 => cur.show_hidden = false,
                            204 => cur.show_hidden = true,
                            205 => cur.show_ext = !cur.show_ext,
                            206 => cur.folders_first = !cur.folders_first,
                            207 => cur.folder_previews = !cur.folder_previews,
                            208 => cur.confirm_trash = !cur.confirm_trash,
                            209 => cur.nav_visible = !cur.nav_visible,
                            210 => cur.hide_empty_drives = !cur.hide_empty_drives,
                            301 => cur.index_search = !cur.index_search,
                            302 => cur.search_contents = !cur.search_contents,
                            303 => cur.search_hidden = !cur.search_hidden,
                            90 => {
                                cur.restore_tab_defaults(OptionsTab::from_index(active_tab));
                                status_msg = "Defaults restored (click Apply or OK).".into();
                            }
                            _ => {}
                        }
                        need_draw = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        return outcome;
                    } else if ks == XK_RETURN {
                        if cur.has_changes(&base) {
                            on_apply(&cur);
                            outcome.applied_values = Some(cur.clone());
                        }
                        return outcome;
                    }
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(_) => return outcome,
        }
    }
}
