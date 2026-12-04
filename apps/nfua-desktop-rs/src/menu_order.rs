//! Desktop right-click menu customization + real interactive 200% HiDPI Menu Arranger dialog.
//!
//! Persists to `~/.config/nfua/desktop/config.json` (`menu_order`, `menu_hidden`) AND
//! `~/.config/nfua/desktop/menu_order.json`, 1:1 with Python `nfua-desktop/menus.py`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::context_menu::MenuItem;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::window_geom;
use serde_json::{Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const MENU_SEP: &str = "---";
pub const TOOL_EDIT: &str = "Edit this menu";
pub const TOOL_ARRANGE: &str = "Arrange this menu...";

#[derive(Debug, Clone, Default)]
pub struct MenuCustomization {
    pub order: HashMap<String, Vec<String>>,
    pub hidden: HashMap<String, Vec<String>>,
}

impl MenuCustomization {
    pub fn load_from(config_file: &Path) -> Self {
        let mut out = Self::default();
        let map = config::read(config_file);
        out.merge_from_map(&map);
        if let Some(dir) = config_file.parent() {
            let sidecar = dir.join("menu_order.json");
            if sidecar.is_file() {
                let smap = config::read(&sidecar);
                out.merge_from_map(&smap);
            }
        }
        out
    }

    fn merge_from_map(&mut self, map: &Map<String, Value>) {
        if let Some(obj) = map.get("menu_order").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if !list.is_empty() {
                        self.order.insert(k.clone(), list);
                    }
                }
            }
        }
        if let Some(obj) = map.get("menu_hidden").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    self.hidden.insert(k.clone(), list);
                }
            }
        }
    }

    pub fn save_to(&self, config_file: &Path) -> Result<(), String> {
        let mut order_obj = Map::new();
        for (k, v) in &self.order {
            if !v.is_empty() {
                order_obj.insert(
                    k.clone(),
                    Value::Array(v.iter().cloned().map(Value::String).collect()),
                );
            }
        }
        let mut hidden_obj = Map::new();
        for (k, v) in &self.hidden {
            if !v.is_empty() {
                hidden_obj.insert(
                    k.clone(),
                    Value::Array(v.iter().cloned().map(Value::String).collect()),
                );
            }
        }

        let mut ch = Map::new();
        ch.insert("menu_order".into(), Value::Object(order_obj.clone()));
        ch.insert("menu_hidden".into(), Value::Object(hidden_obj.clone()));
        config::merge_write(config_file, &ch, &[], true).map_err(|e| e.to_string())?;

        if let Some(dir) = config_file.parent() {
            let sidecar: PathBuf = dir.join("menu_order.json");
            let mut root = Map::new();
            root.insert("menu_order".into(), Value::Object(order_obj));
            root.insert("menu_hidden".into(), Value::Object(hidden_obj));
            let _ = config::merge_write(&sidecar, &root, &[], true);
        }
        Ok(())
    }

    pub fn order_for(&self, kind: &str) -> &[String] {
        self.order.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn hidden_for(&self, kind: &str) -> &[String] {
        self.hidden.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn set_surface(&mut self, kind: &str, order: Vec<String>, hidden: Vec<String>) {
        if order.is_empty() {
            self.order.remove(kind);
        } else {
            self.order.insert(kind.to_string(), order);
        }
        if hidden.is_empty() {
            self.hidden.remove(kind);
        } else {
            self.hidden.insert(kind.to_string(), hidden);
        }
    }
}

pub fn menu_item_key(item: &MenuItem) -> Option<String> {
    let raw = match item {
        MenuItem::Separator => return None,
        MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => label.trim(),
    };
    if raw.starts_with("Undo ") || raw == "Undo" {
        return Some("Undo".to_string());
    }
    if raw.starts_with("Redo ") || raw == "Redo" {
        return Some("Redo".to_string());
    }
    if let Some((prefix, _)) = raw.split_once('"') {
        let p = prefix.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    if raw == "Rename..." {
        return Some("Rename".to_string());
    }
    Some(raw.to_string())
}

pub fn default_menu_keys(items: &[MenuItem]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for it in items {
        if let Some(k) = menu_item_key(it) {
            if seen.insert(k.clone()) {
                out.push(k);
            }
        }
    }
    out
}

pub fn merge_order_keys(saved: &[String], defaults: &[String]) -> Vec<String> {
    if saved.is_empty() {
        return defaults.to_vec();
    }
    let mut out: Vec<String> = saved
        .iter()
        .filter(|k| k.as_str() != MENU_SEP)
        .cloned()
        .collect();
    let mut have: HashSet<String> = out.iter().cloned().collect();
    let mut prev: Option<String> = None;
    for k in defaults {
        if k == MENU_SEP {
            continue;
        }
        if !have.contains(k) {
            let pos = prev
                .as_ref()
                .and_then(|pk| out.iter().position(|x| x == pk))
                .map(|i| i + 1)
                .unwrap_or(out.len());
            out.insert(pos, k.clone());
            have.insert(k.clone());
        }
        prev = Some(k.clone());
    }
    out
}

pub fn apply_menu_order(
    items: Vec<MenuItem>,
    order: &[String],
    hidden: &[String],
    show_tools: bool,
) -> Vec<MenuItem> {
    let hidden_set: HashSet<&str> = hidden.iter().map(String::as_str).collect();
    let is_tool = |k: &str| k == TOOL_EDIT || k == TOOL_ARRANGE;

    if order.is_empty() {
        let mut filtered = Vec::with_capacity(items.len());
        for it in items {
            match &it {
                MenuItem::Separator => filtered.push(it),
                _ => {
                    if let Some(k) = menu_item_key(&it) {
                        if hidden_set.contains(k.as_str()) && !(show_tools && is_tool(&k)) {
                            continue;
                        }
                    }
                    filtered.push(it);
                }
            }
        }
        return collapse_separators(filtered);
    }

    let mut rank: HashMap<&str, usize> = HashMap::new();
    let mut sep_positions: Vec<usize> = Vec::new();
    for (i, k) in order.iter().enumerate() {
        if k == MENU_SEP {
            sep_positions.push(i);
        } else {
            rank.entry(k.as_str()).or_insert(i);
        }
    }

    let mut placed: Vec<(f64, usize, bool, MenuItem)> = Vec::new();
    let mut last_rank = -1.0_f64;
    let mut prev_was_sep = false;

    for (orig_idx, it) in items.into_iter().enumerate() {
        if matches!(it, MenuItem::Separator) {
            prev_was_sep = true;
            continue;
        }
        let key = menu_item_key(&it).unwrap_or_default();
        if hidden_set.contains(key.as_str()) && !(show_tools && is_tool(&key)) {
            prev_was_sep = false;
            continue;
        }
        let (r, line_before) = if let Some(&ri) = rank.get(key.as_str()) {
            last_rank = ri as f64;
            (ri as f64, false)
        } else {
            let synth = last_rank + 0.0001 * ((orig_idx + 1) as f64);
            (synth, prev_was_sep)
        };
        placed.push((r, orig_idx, line_before, it));
        prev_was_sep = false;
    }

    placed.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut out = Vec::with_capacity(placed.len() + sep_positions.len());
    let mut prev_rank: Option<f64> = None;
    for (r, _, line_before, it) in placed {
        if let Some(pr) = prev_rank {
            let need_sep = line_before
                || sep_positions
                    .iter()
                    .any(|&s| (s as f64) > pr && (s as f64) < r);
            if need_sep {
                out.push(MenuItem::Separator);
            }
        }
        out.push(it);
        prev_rank = Some(r);
    }

    collapse_separators(out)
}

fn collapse_separators(items: Vec<MenuItem>) -> Vec<MenuItem> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if matches!(it, MenuItem::Separator) {
            if out.is_empty() || matches!(out.last(), Some(MenuItem::Separator)) {
                continue;
            }
        }
        out.push(it);
    }
    while matches!(out.last(), Some(MenuItem::Separator)) {
        out.pop();
    }
    out
}

#[derive(Debug, Clone)]
pub struct MenuArrangerOutcome {
    pub order: Vec<String>,
    pub hidden: Vec<String>,
    pub reset_default: bool,
}

fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

fn hit_rect(px: i32, py: i32, r: (i32, i32, i32, i32)) -> bool {
    r.2 > 0 && r.3 > 0 && px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
}

fn blend_pixel_aa(surf: &mut ShmSurface, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h || alpha <= 0.0 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let px = surf.pixels_mut();
    if idx + 3 >= px.len() {
        return;
    }
    let inv = 1.0 - a;
    px[idx] = (rgb.2 as f32 * a + px[idx] as f32 * inv).round() as u8;
    px[idx + 1] = (rgb.1 as f32 * a + px[idx + 1] as f32 * inv).round() as u8;
    px[idx + 2] = (rgb.0 as f32 * a + px[idx + 2] as f32 * inv).round() as u8;
    px[idx + 3] = 255;
}

fn fill_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: (u8, u8, u8)) {
    let x0 = (cx - radius - 1.0).floor() as i32;
    let x1 = (cx + radius + 1.0).ceil() as i32;
    let y0 = (cy - radius - 1.0).floor() as i32;
    let y1 = (cy + radius + 1.0).ceil() as i32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_aa(surf, px, py, rgb, cov);
            }
        }
    }
}

fn fill_pill_aa(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8)) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = (h as f32 * 0.5).min(w as f32 * 0.5);
    let lx = x as f32 + r;
    let rx = (x + w) as f32 - r;
    let cy = y as f32 + h as f32 * 0.5;
    let x0 = x - 1;
    let x1 = x + w + 1;
    let y0 = y - 1;
    let y1 = y + h + 1;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let clamped_x = fx.clamp(lx, rx);
            let dx = fx - clamped_x;
            let dy = fy - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_aa(surf, px, py, rgb, cov);
            }
        }
    }
}

fn draw_drag_grip(
    surf: &mut ShmSurface,
    x: i32,
    ry: i32,
    row_h: i32,
    scale: f32,
    col: (u8, u8, u8),
) {
    let dot = sp(2, scale).max(2);
    let gap_x = sp(3, scale).max(2);
    let gap_y = sp(3, scale).max(2);
    let total_h = dot * 3 + gap_y * 2;
    let y0 = ry + (row_h - total_h) / 2;
    for r in 0..3 {
        for c in 0..2 {
            surf.fill_rect(x + c * (dot + gap_x), y0 + r * (dot + gap_y), dot, dot, col);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    accent: (u8, u8, u8),
    off_track: (u8, u8, u8),
    knob_col: (u8, u8, u8),
    scale: f32,
) {
    fill_pill_aa(surf, x, y, w, h, if on { accent } else { off_track });
    let inset = (2.0 * scale).max(2.0);
    let r = (h as f32 * 0.5 - inset).max(2.0);
    let cy = y as f32 + h as f32 * 0.5;
    let cx = if on {
        (x + w) as f32 - h as f32 * 0.5
    } else {
        x as f32 + h as f32 * 0.5
    };
    fill_circle_aa(surf, cx, cy, r, knob_col);
}

fn reorder_row(rows: &mut Vec<(String, bool)>, src_idx: usize, drop_idx: usize) -> Option<usize> {
    if src_idx >= rows.len() || rows.len() <= 1 {
        return None;
    }
    let clamped_drop = drop_idx.min(rows.len());
    let target = if clamped_drop > src_idx {
        clamped_drop - 1
    } else {
        clamped_drop
    }
    .min(rows.len() - 1);
    if target == src_idx {
        return None;
    }
    let item = rows.remove(src_idx);
    rows.insert(target, item);
    Some(target)
}

struct RowDrag {
    src_idx: usize,
    press_x: i32,
    press_y: i32,
    pointer_y: i32,
    active: bool,
    drop_idx: usize,
}

/// Interactive 200% HiDPI modal dialog to reorder / hide Desktop right-click menu entries.
#[allow(clippy::too_many_arguments)]
pub fn show_menu_arranger_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    initial_keys: &[String],
    default_keys: &[String],
    initial_hidden: &[String],
    repaint_parent: &mut dyn FnMut(),
) -> Option<MenuArrangerOutcome> {
    show_menu_arranger_dialog_titled(
        conn,
        screen_num,
        parent,
        text,
        scale,
        "Arrange menu — Desktop",
        "Arrange Desktop right-click menu",
        initial_keys,
        default_keys,
        initial_hidden,
        repaint_parent,
    )
}

/// Interactive 200% HiDPI modal dialog with explicit window title and heading.
#[allow(clippy::too_many_arguments)]
pub fn show_menu_arranger_dialog_titled(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    win_title: &str,
    heading: &str,
    initial_keys: &[String],
    default_keys: &[String],
    initial_hidden: &[String],
    repaint_parent: &mut dyn FnMut(),
) -> Option<MenuArrangerOutcome> {
    let screen = &conn.setup().roots[screen_num];
    let w_req = sp(480, scale) as u32;
    let h_req = sp(500, scale) as u32;
    let cx = (screen.width_in_pixels as i32 - w_req as i32) / 2;
    let cy = (screen.height_in_pixels as i32 - h_req as i32) / 2;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w_req, h_req, w_req, h_req);
    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return None;
    };
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;
    window_geom::set_window_title(conn, win, win_title);
    window_geom::set_wm_class(conn, win, "nfua-desktop", "NfuaDesktopDialog");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);

    let th = theme::current_theme();
    let light = th.apps_mode == ThemeMode::Light;
    let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
    let bg = if light { (240, 240, 240) } else { (32, 32, 32) };
    // Switch tracks, drop line and the default button border: visible for any accent
    let accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
    let field_bg = if light { (255, 255, 255) } else { (25, 25, 25) };
    let card_bg = if light { (248, 251, 255) } else { (42, 48, 56) };
    let slot_bg = if light { (235, 238, 242) } else { (20, 20, 20) };
    let row_hov = if light { (242, 246, 250) } else { (36, 36, 36) };
    let border = if light { (204, 204, 204) } else { (72, 72, 72) };
    let rule = if light { (215, 215, 215) } else { (56, 56, 56) };
    let btn_bg = if light { (225, 225, 225) } else { (51, 51, 51) };
    let btn_hov = if light { (229, 241, 251) } else { (68, 68, 68) };
    let sel_bg = if light { (204, 232, 255) } else { (45, 76, 108) };
    let fg = if light { (0, 0, 0) } else { (240, 240, 240) };
    let dim = if light { (96, 96, 96) } else { (160, 160, 160) };
    let disabled = if light { (150, 150, 150) } else { (110, 110, 110) };
    let grip_col = if light { (164, 164, 164) } else { (112, 112, 112) };
    let grip_hi = if light { (110, 110, 110) } else { (176, 176, 176) };
    let sw_off = if light { (178, 178, 178) } else { (86, 86, 86) };
    let tag_bg = if light { (232, 232, 232) } else { (48, 48, 48) };

    let mut rows: Vec<(String, bool)> = initial_keys
        .iter()
        .map(|k| (k.clone(), !initial_hidden.iter().any(|h| h == k)))
        .collect();
    if rows.is_empty() {
        rows = default_keys.iter().map(|k| (k.clone(), true)).collect();
    }
    let mut sel: usize = 0;
    let mut scroll: usize = 0;
    let mut is_reset = false;
    let mut hover_id: u8 = 0;
    let mut hover_row: Option<usize> = None;
    let mut drag: Option<RowDrag> = None;
    let mut need_draw = true;
    let mut mapped = false;
    let mut row_rects: Vec<(usize, (i32, i32, i32, i32), (i32, i32, i32, i32))> = Vec::new();

    let mut outcome: Option<MenuArrangerOutcome> = None;

    'dlg: loop {
        let w = cw as i32;
        let h = ch as i32;
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let head_y = pad;
        let sub_y = head_y + sp(21, scale);
        let list_x = pad;
        let list_y = sub_y + sp(22, scale);
        let btn_col_w = sp(114, scale);
        let list_w = w - pad * 3 - btn_col_w;
        let list_h = h - list_y - sp(54, scale);
        let row_h = sp(28, scale);
        let vis_rows = (list_h / row_h).max(1) as usize;
        let max_scroll = rows.len().saturating_sub(vis_rows);
        if scroll > max_scroll {
            scroll = max_scroll;
        }
        if !rows.is_empty() && sel >= rows.len() {
            sel = rows.len() - 1;
        }

        let side_x = list_x + list_w + pad;
        let sbtn_h = sp(28, scale);
        let up_r = (side_x, list_y, btn_col_w, sbtn_h);
        let down_r = (side_x, list_y + sbtn_h + sp(8, scale), btn_col_w, sbtn_h);
        let toggle_r = (side_x, list_y + (sbtn_h + sp(8, scale)) * 2, btn_col_w, sbtn_h);
        let reset_r = (side_x, list_y + list_h - sbtn_h, btn_col_w, sbtn_h);

        let bbtn_w = sp(86, scale);
        let bbtn_h = sp(28, scale);
        let bbtn_y = h - pad - bbtn_h;
        let cancel_r = (w - pad - bbtn_w, bbtn_y, bbtn_w, bbtn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - bbtn_w, bbtn_y, bbtn_w, bbtn_h);

        if need_draw {
            need_draw = false;
            row_rects.clear();
            surf.fill_rect(0, 0, w, h, bg);
            let (asc_b, _, _) = text.line_metrics(13.5, scale, FontRole::UiBold);
            surf.draw_text(text, pad, head_y + asc_b, w - pad, heading, 13.5, scale, FontRole::UiBold, fg);
            let (asc_s, _, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
            let sub_txt = text.elide_right(
                "Drag rows to reorder or toggle switches to hide. Shift+right-click shows all.",
                w - pad * 2,
                10.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                pad,
                sub_y + asc_s,
                w - pad,
                &sub_txt,
                10.0,
                scale,
                FontRole::UiRegular,
                dim,
            );

            surf.fill_rect(list_x, list_y, list_w, list_h, field_bg);
            surf.stroke_rect(list_x, list_y, list_w, list_h, t1, border);
            let has_sb = rows.len() > vis_rows;
            let sb_w = if has_sb { sp(6, scale) } else { 0 };
            let inner_w = list_w - t1 * 2 - sb_w;
            let (asc_r, desc_r, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let (asc_t, desc_t, _) = text.line_metrics(9.5, scale, FontRole::UiRegular);

            let sw_w = sp(30, scale);
            let sw_h = sp(15, scale);
            let hidden_tw = text.measure_width("Hidden", 9.5, scale, FontRole::UiRegular);
            let tag_pad_x = sp(5, scale);
            let tag_w = hidden_tw + tag_pad_x * 2;
            let tag_h = sp(16, scale);

            let active_drag_src = drag.as_ref().filter(|d| d.active).map(|d| d.src_idx);

            let draw_row_content = |surf: &mut ShmSurface,
                                    text: &mut TextEngine,
                                    rx: i32,
                                    ry: i32,
                                    rw: i32,
                                    label: &str,
                                    visible: bool,
                                    gcol: (u8, u8, u8),
                                    dimmed_slot: bool| {
                let grip_x = rx + sp(9, scale);
                draw_drag_grip(surf, grip_x, ry, row_h, scale, gcol);

                let sw_x = rx + rw - sp(10, scale) - sw_w;
                let sw_y = ry + (row_h - sw_h) / 2;
                let track_on = if dimmed_slot { sw_off } else { accent };
                let knob_col = theme::contrast_ink(if visible { track_on } else { sw_off });
                draw_pill_switch(surf, sw_x, sw_y, sw_w, sw_h, visible, track_on, sw_off, knob_col, scale);

                let right_limit = if !visible {
                    let tx_tag = sw_x - sp(8, scale) - tag_w;
                    let ty_tag = ry + (row_h - tag_h) / 2;
                    surf.fill_rect(tx_tag, ty_tag, tag_w, tag_h, tag_bg);
                    let tby = ty_tag + (tag_h + asc_t - desc_t) / 2;
                    surf.draw_text(
                        text,
                        tx_tag + tag_pad_x,
                        tby,
                        tx_tag + tag_w - 1,
                        "Hidden",
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        disabled,
                    );
                    tx_tag - sp(6, scale)
                } else {
                    sw_x - sp(8, scale)
                };

                let tx = grip_x + sp(14, scale);
                let tcol = if dimmed_slot || !visible { disabled } else { fg };
                let max_lbl_w = (right_limit - tx).max(24);
                let disp = text.elide_right(label, max_lbl_w, 12.0, scale, FontRole::UiRegular);
                let by = ry + (row_h + asc_r - desc_r) / 2;
                surf.draw_text(text, tx, by, right_limit, &disp, 12.0, scale, FontRole::UiRegular, tcol);
            };

            for (vi, (idx, (label, visible))) in rows.iter().enumerate().skip(scroll).take(vis_rows).enumerate() {
                let ry = list_y + t1 + (vi as i32) * row_h;
                let rx = list_x + t1;
                let is_drag_src = active_drag_src == Some(idx);
                if is_drag_src {
                    surf.fill_rect(rx, ry, inner_w, row_h, slot_bg);
                } else if idx == sel {
                    surf.fill_rect(rx, ry, inner_w, row_h, sel_bg);
                } else if hover_row == Some(idx) && active_drag_src.is_none() {
                    surf.fill_rect(rx, ry, inner_w, row_h, row_hov);
                }

                let gcol = if is_drag_src {
                    disabled
                } else if idx == sel || hover_row == Some(idx) {
                    grip_hi
                } else {
                    grip_col
                };
                draw_row_content(&mut surf, text, rx, ry, inner_w, label, *visible, gcol, is_drag_src);

                // Subtle row divider hairline
                if vi + 1 < vis_rows && idx + 1 < rows.len() {
                    surf.fill_rect(rx + sp(8, scale), ry + row_h - t1, inner_w - sp(16, scale), t1, rule);
                }

                let sw_x = rx + inner_w - sp(10, scale) - sw_w;
                let sw_hit = (sw_x - sp(6, scale), ry, sw_w + sp(12, scale), row_h);
                row_rects.push((idx, (rx, ry, inner_w, row_h), sw_hit));
            }

            // Subtle scrollbar thumb when list overflows
            if has_sb {
                let sb_x = list_x + list_w - t1 - sb_w + sp(1, scale);
                let sb_track_h = (list_h - t1 * 2 - sp(4, scale)).max(12);
                let thumb_h = ((vis_rows as f32 / rows.len() as f32) * sb_track_h as f32)
                    .round()
                    .max(sp(18, scale) as f32) as i32;
                let thumb_y = list_y
                    + t1
                    + sp(2, scale)
                    + if max_scroll > 0 {
                        ((scroll as f32 / max_scroll as f32) * (sb_track_h - thumb_h) as f32).round() as i32
                    } else {
                        0
                    };
                surf.fill_rect(sb_x, thumb_y, (sb_w - sp(2, scale)).max(2), thumb_h, border);
            }

            // Live drag-and-drop insertion indicator + floating elevated preview card
            if let Some(ref d) = drag {
                if d.active && d.src_idx < rows.len() {
                    let line_h = sp(2, scale).max(2);
                    let raw_line_y = list_y + t1 + ((d.drop_idx as i32 - scroll as i32) * row_h) - line_h / 2;
                    // `max` first: a list shorter than one line must not make `min > max` (clamp panics).
                    let line_y = raw_line_y.min(list_y + list_h - t1 - line_h).max(list_y + t1);
                    let lx = list_x + t1 + sp(4, scale);
                    let lw = inner_w - sp(8, scale);
                    surf.fill_rect(lx, line_y, lw, line_h, accent);
                    let cap = sp(4, scale).max(3);
                    surf.fill_rect(lx, line_y - (cap - line_h) / 2, cap, cap, accent);
                    surf.fill_rect(lx + lw - cap, line_y - (cap - line_h) / 2, cap, cap, accent);

                    let card_x = list_x + t1 + sp(4, scale);
                    let card_w = (inner_w - sp(8, scale)).max(60);
                    let card_y = (d.pointer_y - row_h / 2)
                        .clamp(list_y + t1, (list_y + list_h - t1 - row_h).max(list_y + t1));
                    let sh = sp(3, scale).max(2);
                    surf.blend_rect(card_x + sh, card_y + sh, card_w, row_h, (0, 0, 0), 48);
                    surf.fill_rect(card_x, card_y, card_w, row_h, card_bg);
                    surf.stroke_rect(card_x, card_y, card_w, row_h, t1, accent);
                    let (ref dlabel, dvis) = rows[d.src_idx];
                    draw_row_content(&mut surf, text, card_x, card_y, card_w, dlabel, dvis, accent, false);
                }
            }

            let draw_btn = |surf: &mut ShmSurface,
                            text: &mut TextEngine,
                            r: (i32, i32, i32, i32),
                            lbl: &str,
                            hov: bool,
                            primary: bool,
                            en: bool| {
                let bbg = if !en { btn_bg } else if hov { btn_hov } else { btn_bg };
                let bbd = if !en { border } else if primary { accent } else { border };
                let bw = if primary && en { sp(2, scale) } else { t1 };
                surf.fill_rect(r.0, r.1, r.2, r.3, bbg);
                surf.stroke_rect(r.0, r.1, r.2, r.3, bw, bbd);
                let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
                let tx = r.0 + (r.2 - tw) / 2;
                let by = r.1 + (r.3 + asc_r - desc_r) / 2;
                surf.draw_text(text, tx, by, r.0 + r.2 - 2, lbl, 12.0, scale, FontRole::UiRegular, if en { fg } else { disabled });
            };

            let can_up = !rows.is_empty() && sel > 0;
            let can_down = !rows.is_empty() && sel + 1 < rows.len();
            let toggle_lbl = if rows.get(sel).is_some_and(|r| r.1) { "Hide" } else { "Show" };
            draw_btn(&mut surf, text, up_r, "Move Up", hover_id == 1, false, can_up);
            draw_btn(&mut surf, text, down_r, "Move Down", hover_id == 2, false, can_down);
            draw_btn(&mut surf, text, toggle_r, toggle_lbl, hover_id == 3, false, !rows.is_empty());
            draw_btn(&mut surf, text, reset_r, "Reset default", hover_id == 4, false, true);

            surf.fill_rect(pad, bbtn_y - sp(10, scale), w - pad * 2, t1, rule);
            draw_btn(&mut surf, text, ok_r, "OK", hover_id == 5, true, true);
            draw_btn(&mut surf, text, cancel_r, "Cancel", hover_id == 6, false, true);

            let _ = surf.present(conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(conn, win, gc, depth);
                mapped = true;
            }
            let _ = conn.flush();
        }

        let mut moved = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.data.as_data32()[0] == wm_delete => {
                    break 'dlg;
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some(ref mut d) = drag {
                        d.pointer_y = my;
                        if !d.active {
                            let thresh = sp(4, scale).max(4);
                            if (mx - d.press_x).abs() >= thresh || (my - d.press_y).abs() >= thresh {
                                d.active = true;
                            }
                        }
                        if d.active {
                            if my < list_y + row_h / 2 && scroll > 0 {
                                scroll = scroll.saturating_sub(1);
                            } else if my > list_y + list_h - row_h / 2 && scroll < max_scroll {
                                scroll = (scroll + 1).min(max_scroll);
                            }
                            let rel_y = my - (list_y + t1);
                            let raw_slot = if rel_y <= 0 {
                                0isize
                            } else {
                                ((rel_y + row_h / 2) / row_h) as isize
                            };
                            d.drop_idx = (scroll as isize + raw_slot).clamp(0, rows.len() as isize) as usize;
                            need_draw = true;
                        }
                        continue;
                    }
                    let nh = if hit_rect(mx, my, up_r) {
                        1
                    } else if hit_rect(mx, my, down_r) {
                        2
                    } else if hit_rect(mx, my, toggle_r) {
                        3
                    } else if hit_rect(mx, my, reset_r) {
                        4
                    } else if hit_rect(mx, my, ok_r) {
                        5
                    } else if hit_rect(mx, my, cancel_r) {
                        6
                    } else {
                        0
                    };
                    let n_row = row_rects
                        .iter()
                        .find(|&&(_, rrect, _)| hit_rect(mx, my, rrect))
                        .map(|&(idx, _, _)| idx);
                    if nh != hover_id || n_row != hover_row {
                        hover_id = nh;
                        hover_row = n_row;
                        need_draw = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == win && br.detail == 1 => {
                    if let Some(d) = drag.take() {
                        if d.active {
                            if let Some(new_sel) = reorder_row(&mut rows, d.src_idx, d.drop_idx) {
                                sel = new_sel;
                                is_reset = false;
                                moved = true;
                            }
                        }
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win => {
                    // 1 row per event: the 3x wheel driver sends 3 events per notch
                    if matches!(bp.detail, 4..=7) {
                        match bp.detail {
                            4 => scroll = scroll.saturating_sub(1),
                            5 => scroll = (scroll + 1).min(max_scroll),
                            _ => {}
                        }
                        need_draw = true;
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, ok_r) {
                        outcome = Some(if is_reset {
                            MenuArrangerOutcome {
                                order: Vec::new(),
                                hidden: Vec::new(),
                                reset_default: true,
                            }
                        } else {
                            MenuArrangerOutcome {
                                order: rows.iter().map(|(k, _)| k.clone()).collect(),
                                hidden: rows.iter().filter(|(_, v)| !*v).map(|(k, _)| k.clone()).collect(),
                                reset_default: false,
                            }
                        });
                        break 'dlg;
                    } else if hit_rect(mx, my, cancel_r) {
                        break 'dlg;
                    } else if hit_rect(mx, my, up_r) && sel > 0 && sel < rows.len() {
                        rows.swap(sel - 1, sel);
                        sel -= 1;
                        is_reset = false;
                        moved = true;
                        need_draw = true;
                    } else if hit_rect(mx, my, down_r) && sel + 1 < rows.len() {
                        rows.swap(sel, sel + 1);
                        sel += 1;
                        is_reset = false;
                        moved = true;
                        need_draw = true;
                    } else if hit_rect(mx, my, toggle_r) && sel < rows.len() {
                        rows[sel].1 = !rows[sel].1;
                        is_reset = false;
                        need_draw = true;
                    } else if hit_rect(mx, my, reset_r) {
                        rows = default_keys.iter().map(|k| (k.clone(), true)).collect();
                        sel = 0;
                        scroll = 0;
                        is_reset = true;
                        drag = None;
                        need_draw = true;
                    } else {
                        for &(idx, rrect, sw_rect) in &row_rects {
                            if hit_rect(mx, my, rrect) {
                                sel = idx;
                                if hit_rect(mx, my, sw_rect) {
                                    rows[idx].1 = !rows[idx].1;
                                    is_reset = false;
                                } else {
                                    drag = Some(RowDrag {
                                        src_idx: idx,
                                        press_x: mx,
                                        press_y: my,
                                        pointer_y: my,
                                        active: false,
                                        drop_idx: idx,
                                    });
                                }
                                need_draw = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let alt = (u16::from(kp.state) & 8) != 0;
                    if ks == XK_ESCAPE {
                        if drag.take().is_some() {
                            need_draw = true;
                        } else {
                            break 'dlg;
                        }
                    } else if ks == XK_RETURN {
                        outcome = Some(if is_reset {
                            MenuArrangerOutcome {
                                order: Vec::new(),
                                hidden: Vec::new(),
                                reset_default: true,
                            }
                        } else {
                            MenuArrangerOutcome {
                                order: rows.iter().map(|(k, _)| k.clone()).collect(),
                                hidden: rows.iter().filter(|(_, v)| !*v).map(|(k, _)| k.clone()).collect(),
                                reset_default: false,
                            }
                        });
                        break 'dlg;
                    } else if ks == XK_UP {
                        if alt && sel > 0 && sel < rows.len() {
                            rows.swap(sel - 1, sel);
                            sel -= 1;
                            is_reset = false;
                        } else {
                            sel = sel.saturating_sub(1);
                        }
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_DOWN {
                        if alt && sel + 1 < rows.len() {
                            rows.swap(sel, sel + 1);
                            sel += 1;
                            is_reset = false;
                        } else if sel + 1 < rows.len() {
                            sel += 1;
                        }
                        moved = true;
                        need_draw = true;
                    } else if ks == 0x20 && sel < rows.len() {
                        rows[sel].1 = !rows[sel].1;
                        is_reset = false;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if moved {
            if sel < scroll {
                scroll = sel;
            } else if sel >= scroll + vis_rows {
                scroll = sel + 1 - vis_rows;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    shm_surface::trim_heap();
    repaint_parent();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reorder_row_drag_drop_indices() {
        let mk = || {
            vec![
                ("A".to_string(), true),
                ("B".to_string(), true),
                ("C".to_string(), false),
                ("D".to_string(), true),
            ]
        };

        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 0, 2), Some(1));
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["B", "A", "C", "D"]);

        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 0, 4), Some(3));
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["B", "C", "D", "A"]);

        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 2, 0), Some(0));
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["C", "A", "B", "D"]);
        assert!(!r[0].1, "visibility flag must move with dragged row");

        // No-op drops onto own slot boundaries
        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 1, 1), None);
        assert_eq!(reorder_row(&mut r, 1, 2), None);
    }
}
