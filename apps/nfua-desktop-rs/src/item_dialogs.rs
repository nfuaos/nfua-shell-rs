//! Native 200% HiDPI modal dialogs for Desktop item operations:
//! - Real File / Folder / `.desktop` Shortcut / Symlink Properties (`General`, `Shortcut`, `Permissions`, `Sharing`)
//! - Real Recycle Bin Properties (item count, total size, location, `Empty Recycle Bin`)
//! - Quick Look (`Ctrl+Space`) preview modal (image, archive, text/code, generic details)
//! - Checksums (`SHA-256` / `MD5`) modal
//! - Destination / Path / App input prompt modal
//!
//! Flat borderless aesthetic matching `nfua-explorer-rs` (thin 1px horizontal section hairlines,
//! zero clunky nested group boxes, Dark/Light theme + accent from `~/.config/nfua/shell/theme.json`).

use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::window_geom;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::{blit_icon_centered_alpha, load_desktop_icon};
use crate::item_ops::{self, ChecksumJob, DesktopEntryFields};
use crate::keytext::TextKeymap;
use crate::snapshots::{self, LayoutSnapshot};

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;

fn calculating_label() -> &'static str {
    i18n::tr("Calculating...")
}

// ---------------------------------------------------------------------------
// Palette & Primitive Drawing Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DlgPalette {
    dialog: (u8, u8, u8),
    tabrow: (u8, u8, u8),
    field: (u8, u8, u8),
    border: (u8, u8, u8),
    field_focus: (u8, u8, u8),
    rule: (u8, u8, u8),
    btn: (u8, u8, u8),
    btn_hov: (u8, u8, u8),
    accent: (u8, u8, u8),
    text: (u8, u8, u8),
    dim: (u8, u8, u8),
    disabled: (u8, u8, u8),
    note: (u8, u8, u8),
}

impl DlgPalette {
    fn current() -> Self {
        let th = theme::current_theme();
        let light = th.apps_mode == ThemeMode::Light;
        let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
        Self::for_mode(light, accent)
    }

    fn for_mode(light: bool, accent: (u8, u8, u8)) -> Self {
        let surface = if light { (240, 240, 240) } else { (32, 32, 32) };
        let accent = theme::ensure_visible_on_bg(accent, surface, 3.5);
        if light {
            Self {
                dialog: (240, 240, 240),
                tabrow: (246, 246, 246),
                field: (255, 255, 255),
                border: (192, 192, 192),
                field_focus: accent,
                rule: (216, 216, 216),
                btn: (225, 225, 225),
                btn_hov: (229, 241, 251),
                accent,
                text: (0, 0, 0),
                dim: (96, 96, 96),
                disabled: (146, 146, 146),
                note: (16, 108, 184),
            }
        } else {
            Self {
                dialog: (32, 32, 32),
                tabrow: (38, 38, 38),
                field: (25, 25, 25),
                border: (72, 72, 72),
                field_focus: accent,
                rule: (56, 56, 56),
                btn: (51, 51, 51),
                btn_hov: (68, 68, 68),
                accent,
                text: (240, 240, 240),
                dim: (160, 160, 160),
                disabled: (110, 110, 110),
                note: (118, 196, 255),
            }
        }
    }
}

fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

fn hit_rect(px: i32, py: i32, r: (i32, i32, i32, i32)) -> bool {
    r.2 > 0 && r.3 > 0 && px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
}

#[allow(clippy::too_many_arguments)]
fn draw_text_top(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y_top: i32,
    max_x: i32,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: (u8, u8, u8),
) {
    let (asc, _, _) = text.line_metrics(pt, scale, role);
    surf.draw_text(text, x, y_top + asc, max_x, s, pt, scale, role, col);
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &DlgPalette,
    r: (i32, i32, i32, i32),
    label: &str,
    hovered: bool,
    primary: bool,
    enabled: bool,
    scale: f32,
) {
    let t1 = sp(1, scale).max(1);
    let bg = if !enabled {
        pal.btn
    } else if hovered {
        pal.btn_hov
    } else {
        pal.btn
    };
    let bd = if !enabled {
        pal.border
    } else if primary {
        pal.accent
    } else {
        pal.border
    };
    let bw = if primary && enabled { sp(2, scale) } else { t1 };
    surf.fill_rect(r.0, r.1, r.2, r.3, bg);
    surf.stroke_rect(r.0, r.1, r.2, r.3, bw, bd);
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
    let tx = r.0 + (r.2 - tw) / 2;
    let by = r.1 + (r.3 + asc - desc) / 2;
    let col = if enabled { pal.text } else { pal.disabled };
    surf.draw_text(text, tx, by, r.0 + r.2 - 2, label, 12.0, scale, FontRole::UiRegular, col);
}

fn draw_checkbox(
    surf: &mut ShmSurface,
    pal: &DlgPalette,
    x: i32,
    y: i32,
    checked: bool,
    enabled: bool,
    scale: f32,
) {
    let sz = sp(13, scale);
    let t1 = sp(1, scale).max(1);
    if checked {
        let fill = if enabled { pal.accent } else { pal.border };
        surf.fill_rect(x, y, sz, sz, fill);
        let tick = theme::contrast_ink(fill);
        let t = sp(2, scale).max(1);
        for i in 0..sp(3, scale) {
            surf.fill_rect(x + sp(3, scale) + i, y + sp(6, scale) + i, t, t, tick);
        }
        for i in 0..sp(5, scale) {
            surf.fill_rect(x + sp(5, scale) + i, y + sp(8, scale) - i, t, t, tick);
        }
    } else {
        surf.fill_rect(x, y, sz, sz, pal.field);
        surf.stroke_rect(x, y, sz, sz, t1, if enabled { pal.border } else { pal.rule });
    }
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

fn draw_radio(
    surf: &mut ShmSurface,
    pal: &DlgPalette,
    x: i32,
    y: i32,
    selected: bool,
    enabled: bool,
    scale: f32,
) {
    let sz = sp(14, scale).max(12) as f32;
    let r = sz * 0.5;
    let cx = x as f32 + r;
    let cy = y as f32 + r;
    let ring_col = if !enabled {
        pal.rule
    } else if selected {
        pal.accent
    } else {
        pal.border
    };
    let ring_w = (1.5 * scale).max(1.5);
    fill_circle_aa(surf, cx, cy, r, ring_col);
    fill_circle_aa(surf, cx, cy, (r - ring_w).max(1.0), pal.field);
    if selected {
        let dot_col = if enabled { pal.accent } else { pal.disabled };
        fill_circle_aa(surf, cx, cy, (r * 0.48).max(2.0), dot_col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_input_field(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &DlgPalette,
    r: (i32, i32, i32, i32),
    value: &str,
    focused: bool,
    scale: f32,
) {
    draw_input_field_sel(surf, text, pal, r, value, focused, false, scale);
}

/// Result of feeding one key press to a single-line dialog text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldKey {
    /// Text or selection changed: repaint.
    Edited,
    /// Not a text-editing key; the caller may handle it (Enter, Escape, Tab, ...).
    Ignored,
}

/// Edit `buf` for one key press: Ctrl+A selects everything (the next typed key or Backspace
/// replaces it), Backspace deletes, and printable keys insert the character of the ACTIVE
/// layout (Ukrainian included). Ctrl / Alt combos never insert letters. `forbid` lists
/// characters the field refuses (e.g. `/` in a file name).
pub(crate) fn edit_field_key(
    buf: &mut String,
    all_selected: &mut bool,
    keymap: &TextKeymap,
    detail: u8,
    state: u16,
    forbid: &[char],
) -> FieldKey {
    const CONTROL: u16 = 1 << 2;
    let sym = keymap.keysym(detail, state & !(1 << 13 | 1 << 14));
    if state & CONTROL != 0 {
        if sym == u32::from(b'a') || sym == u32::from(b'A') {
            *all_selected = !buf.is_empty();
            return FieldKey::Edited;
        }
        return FieldKey::Ignored;
    }
    if sym == XK_BACKSPACE {
        if std::mem::take(all_selected) {
            buf.clear();
        } else {
            buf.pop();
        }
        return FieldKey::Edited;
    }
    match keymap.typed_char(detail, state) {
        Some(ch) if !ch.is_control() => {
            if forbid.contains(&ch) {
                return FieldKey::Ignored;
            }
            if std::mem::take(all_selected) {
                buf.clear();
            }
            buf.push(ch);
            FieldKey::Edited
        }
        _ => FieldKey::Ignored,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_input_field_sel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &DlgPalette,
    r: (i32, i32, i32, i32),
    value: &str,
    focused: bool,
    all_selected: bool,
    scale: f32,
) {
    let t1 = sp(1, scale).max(1);
    surf.fill_rect(r.0, r.1, r.2, r.3, pal.field);
    surf.stroke_rect(
        r.0,
        r.1,
        r.2,
        r.3,
        t1,
        if focused { pal.field_focus } else { pal.border },
    );
    let disp = text.elide_right(value, (r.2 - sp(12, scale)).max(16), 12.0, scale, FontRole::UiRegular);
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let by = r.1 + (r.3 + asc - desc) / 2;
    let selected = focused && all_selected && !disp.is_empty();
    if selected {
        let lw = text.measure_width(&disp, 12.0, scale, FontRole::UiRegular);
        surf.fill_rect(
            r.0 + sp(5, scale),
            r.1 + sp(4, scale),
            lw + sp(2, scale),
            r.3 - sp(8, scale),
            pal.accent,
        );
    }
    surf.draw_text(
        text,
        r.0 + sp(6, scale),
        by,
        r.0 + r.2 - sp(4, scale),
        &disp,
        12.0,
        scale,
        FontRole::UiRegular,
        if selected { (255, 255, 255) } else { pal.text },
    );
    if focused {
        let lw = text.measure_width(&disp, 12.0, scale, FontRole::UiRegular);
        surf.fill_rect(
            r.0 + sp(7, scale) + lw,
            r.1 + sp(4, scale),
            t1,
            r.3 - sp(8, scale),
            pal.text,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_tab_strip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &DlgPalette,
    tabs: &[&str],
    active: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) -> Vec<(i32, i32, i32, i32)> {
    let t1 = sp(1, scale).max(1);
    let t2 = sp(2, scale).max(2);
    let mut rects = Vec::with_capacity(tabs.len());
    let mut tx = x;
    surf.fill_rect(x, y + h - t1, w, t1, pal.rule);
    for (i, &lbl) in tabs.iter().enumerate() {
        let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + sp(22, scale);
        let r = (tx, y, tw, h);
        let is_act = i == active;
        if is_act {
            surf.fill_rect(r.0, r.1, r.2, r.3 - t1, pal.dialog);
            surf.fill_rect(r.0, r.1 + r.3 - t2, r.2, t2, pal.accent);
        }
        let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let by = r.1 + (r.3 + asc - desc) / 2;
        surf.draw_text(
            text,
            r.0 + sp(11, scale),
            by,
            r.0 + r.2 - sp(4, scale),
            lbl,
            12.0,
            scale,
            if is_act { FontRole::UiBold } else { FontRole::UiRegular },
            if is_act { pal.text } else { pal.dim },
        );
        rects.push(r);
        tx += tw + sp(2, scale);
    }
    rects
}

struct ModalWin<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    wm_delete: u32,
    surf: ShmSurface,
    w: i32,
    h: i32,
}

impl<'a> ModalWin<'a> {
    fn open(
        conn: &'a RustConnection,
        screen_num: usize,
        parent: Window,
        title: &str,
        logical_w: i32,
        logical_h: i32,
        scale: f32,
    ) -> Result<Self, String> {
        let screen = &conn.setup().roots[screen_num];
        let w_req = sp(logical_w, scale).max(100) as u32;
        let h_req = sp(logical_h, scale).max(100) as u32;
        let cx = (screen.width_in_pixels as i32 - w_req as i32) / 2;
        let cy = (screen.height_in_pixels as i32 - h_req as i32) / 2;
        let (x, y, cw, ch) =
            window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w_req, h_req, w_req, h_req);
        let zfw = window_geom::create_zero_flicker_window(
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
        )?;
        window_geom::set_window_title(conn, zfw.window, title);
        window_geom::set_wm_class(conn, zfw.window, "nfua-desktop", "NfuaDesktopDialog");
        let _ = conn.change_property32(
            PropMode::REPLACE,
            zfw.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, cw, ch);
        Ok(Self {
            conn,
            win: zfw.window,
            gc: zfw.gc,
            depth: zfw.depth,
            wm_delete: zfw.wm_delete_window,
            surf,
            w: cw as i32,
            h: ch as i32,
        })
    }

    fn show(&mut self) {
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.map_window(self.win);
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    fn present(&mut self) {
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }
}

impl Drop for ModalWin<'_> {
    fn drop(&mut self) {
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
        shm_surface::trim_heap();
    }
}

// ---------------------------------------------------------------------------
// 1. Real File / Folder / Shortcut Properties Dialog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct PropertiesOutcome {
    pub renamed: Option<(PathBuf, PathBuf)>,
    pub perms_changed: bool,
    pub shortcut_changed: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show_file_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    explorer_icons: Option<&Path>,
    folder_style: &str,
    scale: f32,
    paths_list: &[PathBuf],
    allow_mutate: bool,
    repaint_parent: &mut dyn FnMut(),
) -> PropertiesOutcome {
    let mut outcome = PropertiesOutcome::default();
    if paths_list.is_empty() {
        return outcome;
    }
    let pal = DlgPalette::current();
    let single = paths_list.len() == 1;
    let mut current_path = paths_list[0].clone();
    let sym_meta = fs::symlink_metadata(&current_path).ok();
    let is_symlink = single && sym_meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
    let meta = fs::metadata(&current_path).ok().or(sym_meta.clone());
    let is_dir = single && meta.as_ref().is_some_and(|m| m.is_dir());
    let mut orig_name = if single {
        current_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("/")
            .to_string()
    } else {
        let (_, _, nf, nd) = item_ops::folder_stats_with_disk(paths_list, 25_000);
        format!(
            "{nf} {}, {nd} {}",
            i18n::tr("Files"),
            i18n::tr("Folders")
        )
    };
    let is_desktop = single && !is_dir && orig_name.to_ascii_lowercase().ends_with(".desktop");
    let has_shortcut_tab = single && (is_desktop || is_symlink);

    let title = if single {
        let props_lbl = i18n::tr("Properties");
        if is_desktop {
            let disp = item_ops::read_desktop_entry_fields(&current_path)
                .map(|f| f.name)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| orig_name.clone());
            format!("{disp} — {props_lbl}")
        } else {
            format!("{orig_name} — {props_lbl}")
        }
    } else {
        i18n::tr("Multiple items Properties").into()
    };

    let (logical_bytes, disk_bytes, nf, nd) = if is_dir || !single {
        item_ops::folder_stats_with_disk(paths_list, 25_000)
    } else if let Some(ref m) = meta {
        (m.len(), item_ops::file_size_on_disk(m), 1, 0)
    } else {
        (0, 0, 0, 0)
    };

    let mut orig_mode = meta.as_ref().map(|m| m.permissions().mode() & 0o777).unwrap_or(0o644);
    let can_chmod = single
        && allow_mutate
        && meta
            .as_ref()
            .is_some_and(|m| m.uid() == unsafe { libc::getuid() });
    let (owner_name, group_name) = meta
        .as_ref()
        .map(|m| item_ops::owner_group_names(m.uid(), m.gid()))
        .unwrap_or_else(|| ("—".into(), "—".into()));
    let open_apps = if single && !is_dir {
        item_ops::discover_open_with_apps(&current_path)
    } else {
        Vec::new()
    };
    let opens_with_lbl = open_apps
        .first()
        .map(|(n, _)| n.clone())
        .unwrap_or_else(|| i18n::tr("System Default").into());

    let mut orig_desktop_fields = if is_desktop {
        item_ops::read_desktop_entry_fields(&current_path).unwrap_or_default()
    } else {
        DesktopEntryFields::default()
    };
    let mut sc_fields = orig_desktop_fields.clone();
    let mut orig_link_target = if is_symlink {
        fs::read_link(&current_path)
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let mut link_target_text = orig_link_target.clone();

    let launcher_icon = if is_desktop && !sc_fields.icon.is_empty() {
        Some(sc_fields.icon.as_str())
    } else {
        None
    };
    let ic_pix: Option<IconPixmap> = if single {
        load_desktop_icon(
            icons,
            explorer_icons,
            folder_style,
            false,
            true,
            None,
            is_dir,
            launcher_icon,
            sc_fields.is_link,
            Some(&current_path),
            sp(32, scale) as u32,
        )
        .cloned()
    } else {
        icons.load("text-x-generic", sp(32, scale) as u32).cloned()
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PropTab {
        General,
        Shortcut,
        Permissions,
        Sharing,
    }

    let mut tab_kinds: Vec<PropTab> = vec![PropTab::General];
    if has_shortcut_tab {
        tab_kinds.push(PropTab::Shortcut);
    }
    if single {
        tab_kinds.push(PropTab::Permissions);
    }
    if single && is_dir {
        tab_kinds.push(PropTab::Sharing);
    }
    let tabs: Vec<&str> = tab_kinds
        .iter()
        .map(|k| match k {
            PropTab::General => i18n::tr("General"),
            PropTab::Shortcut => i18n::tr("Shortcut"),
            PropTab::Permissions => i18n::tr("Permissions"),
            PropTab::Sharing => i18n::tr("Sharing"),
        })
        .collect();

    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, 462, 540, scale) else {
        return outcome;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let text_keys = TextKeymap::from_connection(conn);

    let mut active_tab: usize = 0;
    let mut name_text = orig_name.clone();
    let mut perm_bits: u32 = orig_mode;
    let mut sha256_str = String::new();
    let mut md5_str = String::new();
    let mut sha_job: Option<ChecksumJob> = None;
    let mut md5_job: Option<ChecksumJob> = None;
    // Hit areas of the last drawn frame: they must outlive it, clicks arrive between two draws
    let mut tab_rects = Vec::new();
    let mut name_rect = (0, 0, 0, 0);
    let mut ro_rect = (0, 0, 0, 0);
    let mut exec_rect = (0, 0, 0, 0);
    let mut openwith_rect: Option<(i32, i32, i32, i32)> = None;
    let mut sha_rect: Option<(i32, i32, i32, i32)> = None;
    let mut md5_rect: Option<(i32, i32, i32, i32)> = None;
    let mut share_rect: Option<(i32, i32, i32, i32)> = None;
    let mut perm_cells: Vec<(u32, (i32, i32, i32, i32))> = Vec::new();
    let mut sc_rects: Vec<(u8, (i32, i32, i32, i32))> = Vec::new();
    let mut sc_term_rect: Option<(i32, i32, i32, i32)> = None;
    let mut status_note = String::new();
    // Focus IDs: 0=none, 1=General name, 10=sc_name, 11=sc_exec/url, 12=sc_path, 13=sc_comment, 14=sc_icon, 15=symlink_target
    let mut focus_id: u8 = 0;
    // Ctrl+A in the focused field: the next typed key / Backspace replaces all of it.
    let mut field_all_selected = false;
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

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
        let px = body_x + sp(2, scale);
        let pw = body_w - sp(4, scale);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let apply_lbl = i18n::tr("Apply");
        let btn_pad = sp(20, scale);
        let btn_w = [ok_lbl, cancel_lbl, apply_lbl]
            .into_iter()
            .map(|lbl| text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + btn_pad)
            .max()
            .unwrap_or(0)
            .max(sp(80, scale))
            .min((w - pad * 2 - sp(16, scale)) / 3);
        let btn_h = sp(26, scale);
        let btn_y = h - sp(37, scale);
        let apply_r = (w - pad - btn_w, btn_y, btn_w, btn_h);
        let cancel_r = (apply_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);

        let is_dirty = (single && name_text.trim() != orig_name)
            || (can_chmod && perm_bits != orig_mode)
            || (is_desktop && sc_fields != orig_desktop_fields)
            || (is_symlink && link_target_text.trim() != orig_link_target);

        for (job, out) in [(&mut sha_job, &mut sha256_str), (&mut md5_job, &mut md5_str)] {
            if let Some(res) = job.as_ref().and_then(ChecksumJob::poll) {
                *job = None;
                match res {
                    Ok(h) => *out = h,
                    Err(e) => {
                        out.clear();
                        status_note = e;
                    }
                }
                need_draw = true;
            }
        }

        if need_draw {
            need_draw = false;
            name_rect = (0, 0, 0, 0);
            ro_rect = (0, 0, 0, 0);
            exec_rect = (0, 0, 0, 0);
            openwith_rect = None;
            sha_rect = None;
            md5_rect = None;
            share_rect = None;
            perm_cells.clear();
            sc_rects.clear();
            sc_term_rect = None;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            tab_rects = draw_tab_strip(
                &mut dlg.surf,
                text,
                &pal,
                &tabs,
                active_tab,
                body_x,
                tab_y,
                body_w,
                tab_h,
                scale,
            );
            dlg.surf.fill_rect(body_x, body_y + body_h, body_w, t1, pal.rule);

            let mut y = body_y + sp(14, scale);
            let cur_tab = tab_kinds.get(active_tab).copied().unwrap_or(PropTab::General);
            match cur_tab {
                PropTab::General => {
                    if let Some(ref pix) = ic_pix {
                        blit_icon_centered_alpha(&mut dlg.surf, px, y, sp(32, scale), pix, 255);
                    }
                    let inp_r = (px + sp(44, scale), y + sp(4, scale), pw - sp(44, scale), sp(24, scale));
                    draw_input_field_sel(&mut dlg.surf, text, &pal, inp_r, &name_text, focus_id == 1, field_all_selected, scale);
                    name_rect = inp_r;

                    y += sp(42, scale);
                    dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                    y += sp(11, scale);

                    let lbl_type = i18n::tr("Type:");
                    let lbl_opens = i18n::tr("Opens with:");
                    let lbl_loc = i18n::tr("Location:");
                    let lbl_size = i18n::tr("Size:");
                    let lbl_dsz = i18n::tr("Size on disk:");
                    let lbl_cont = i18n::tr("Contains:");
                    let lbl_mod = i18n::tr("Modified:");
                    let lbl_acc = i18n::tr("Accessed:");
                    let lbl_attr = i18n::tr("Attributes:");
                    let lbl_csum = i18n::tr("Checksums:");
                    let max_key_w = [
                        lbl_type, lbl_opens, lbl_loc, lbl_size, lbl_dsz, lbl_cont, lbl_mod, lbl_acc,
                        lbl_attr, lbl_csum,
                    ]
                    .into_iter()
                    .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0);
                    let val_x = px + (max_key_w + sp(12, scale)).clamp(sp(104, scale), sp(190, scale));
                    let type_str = if single {
                        let tn = item_ops::type_name(&orig_name, is_dir);
                        if is_dir {
                            tn
                        } else {
                            let mime = item_ops::guess_mime_for_ext(&item_ops::ext_of(&orig_name));
                            format!("{tn} ({mime})")
                        }
                    } else {
                        i18n::tr("Multiple Types").into()
                    };
                    let type_e = text.elide_right(&type_str, px + pw - val_x, 12.0, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, lbl_type, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &type_e, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    if single && !is_dir {
                        draw_text_top(&mut dlg.surf, text, lbl_opens, px, y + sp(1, scale), val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        let open_btn_lbl = i18n::tr("Open");
                        let ow_bw = (text.measure_width(open_btn_lbl, 12.0, scale, FontRole::UiRegular) + sp(18, scale))
                            .max(sp(68, scale));
                        let ow_bh = sp(22, scale);
                        let ow_r = (px + pw - ow_bw, y - sp(2, scale), ow_bw, ow_bh);
                        let ow_e = text.elide_right(&opens_with_lbl, ow_r.0 - val_x - sp(6, scale), 12.0, scale, FontRole::UiRegular);
                        draw_text_top(&mut dlg.surf, text, &ow_e, val_x, y + sp(1, scale), ow_r.0 - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                        draw_button(&mut dlg.surf, text, &pal, ow_r, open_btn_lbl, hover_id == 40, false, true, scale);
                        openwith_rect = Some(ow_r);
                        y += sp(24, scale);
                    }

                    let loc_str = current_path
                        .parent()
                        .map(|p| {
                            if single {
                                p.display().to_string()
                            } else {
                                format!("{} {}", i18n::tr("All in"), p.display())
                            }
                        })
                        .unwrap_or_else(|| "/".into());
                    let loc_e = text.elide_right(&loc_str, px + pw - val_x, 12.0, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, lbl_loc, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &loc_e, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    let sz_str = format!("{} ({})", item_ops::fmt_size(logical_bytes), item_ops::fmt_bytes_full(logical_bytes));
                    draw_text_top(&mut dlg.surf, text, lbl_size, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &sz_str, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    let dsz_str = format!("{} ({})", item_ops::fmt_size(disk_bytes), item_ops::fmt_bytes_full(disk_bytes));
                    draw_text_top(&mut dlg.surf, text, lbl_dsz, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &dsz_str, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    if is_dir || !single {
                        let cont = format!("{nf} {}, {nd} {}", i18n::tr("Files"), i18n::tr("Folders"));
                        draw_text_top(&mut dlg.surf, text, lbl_cont, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        draw_text_top(&mut dlg.surf, text, &cont, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        y += sp(22, scale);
                    }

                    if let Some(ref m) = meta {
                        if single {
                            y += sp(4, scale);
                            dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                            y += sp(11, scale);
                            draw_text_top(&mut dlg.surf, text, lbl_mod, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            draw_text_top(&mut dlg.surf, text, &item_ops::fmt_mtime(m.mtime()), val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            y += sp(22, scale);
                            draw_text_top(&mut dlg.surf, text, lbl_acc, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            draw_text_top(&mut dlg.surf, text, &item_ops::fmt_mtime(m.atime()), val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            y += sp(24, scale);

                            dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                            y += sp(11, scale);
                            draw_text_top(&mut dlg.surf, text, lbl_attr, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            let ro_lbl = i18n::tr("Read-only");
                            let ex_lbl = i18n::tr("Executable");
                            let ro_w = text.measure_width(ro_lbl, 12.0, scale, FontRole::UiRegular) + sp(26, scale);
                            let ro_checked = (perm_bits & 0o222) == 0;
                            draw_checkbox(&mut dlg.surf, &pal, val_x, y + sp(1, scale), ro_checked, can_chmod, scale);
                            let ex_x = (val_x + ro_w + sp(10, scale)).min(px + pw - sp(90, scale));
                            draw_text_top(&mut dlg.surf, text, ro_lbl, val_x + sp(20, scale), y, ex_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                            ro_rect = (val_x, y - sp(2, scale), (ex_x - val_x - sp(4, scale)).max(sp(72, scale)), sp(20, scale));

                            let ex_checked = (perm_bits & 0o111) != 0;
                            draw_checkbox(&mut dlg.surf, &pal, ex_x, y + sp(1, scale), ex_checked, can_chmod, scale);
                            draw_text_top(&mut dlg.surf, text, ex_lbl, ex_x + sp(20, scale), y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            exec_rect = (ex_x, y - sp(2, scale), (px + pw - ex_x).max(sp(72, scale)), sp(20, scale));
                            y += sp(28, scale);

                            if !is_dir && current_path.is_file() {
                                dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                                y += sp(11, scale);
                                draw_text_top(&mut dlg.surf, text, lbl_csum, px, y + sp(3, scale), val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                                let bh = sp(24, scale);
                                let sha_bw = (text.measure_width("SHA-256", 12.0, scale, FontRole::UiRegular) + sp(20, scale)).max(sp(92, scale));
                                let md5_bw = (text.measure_width("MD5", 12.0, scale, FontRole::UiRegular) + sp(20, scale)).max(sp(76, scale));
                                let sr = (val_x, y, sha_bw, bh);
                                draw_button(&mut dlg.surf, text, &pal, sr, "SHA-256", hover_id == 42, false, true, scale);
                                sha_rect = Some(sr);
                                let mr = (val_x + sha_bw + sp(8, scale), y, md5_bw, bh);
                                draw_button(&mut dlg.surf, text, &pal, mr, "MD5", hover_id == 43, false, true, scale);
                                md5_rect = Some(mr);
                                y += sp(30, scale);
                                if !sha256_str.is_empty() {
                                    let s = text.elide_right(&format!("SHA-256: {sha256_str}"), pw, 10.5, scale, FontRole::Mono);
                                    draw_text_top(&mut dlg.surf, text, &s, px, y, px + pw, 10.5, scale, FontRole::Mono, pal.text);
                                    y += sp(18, scale);
                                }
                                if !md5_str.is_empty() {
                                    let s = text.elide_right(&format!("MD5: {md5_str}"), pw, 10.5, scale, FontRole::Mono);
                                    draw_text_top(&mut dlg.surf, text, &s, px, y, px + pw, 10.5, scale, FontRole::Mono, pal.text);
                                }
                            }
                        }
                    }
                }
                PropTab::Shortcut => {
                    let lbl_name = i18n::tr("Name:");
                    let lbl_target_url = i18n::tr("Target URL:");
                    let lbl_target_cmd = i18n::tr("Target / Command:");
                    let lbl_start_in = i18n::tr("Start in:");
                    let lbl_comment = i18n::tr("Comment:");
                    let lbl_icon = i18n::tr("Icon:");
                    let lbl_target = i18n::tr("Target:");
                    let max_lbl_w = [
                        lbl_name, lbl_target_url, lbl_target_cmd, lbl_start_in, lbl_comment, lbl_icon, lbl_target,
                    ]
                    .into_iter()
                    .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0);
                    let val_x = px + (max_lbl_w + sp(12, scale)).clamp(sp(118, scale), sp(195, scale));
                    let inp_w = px + pw - val_x;
                    let inp_h = sp(24, scale);
                    if is_desktop {
                        let fields_rows: Vec<(u8, &str, &str)> = vec![
                            (10, lbl_name, sc_fields.name.as_str()),
                            (
                                11,
                                if sc_fields.is_link { lbl_target_url } else { lbl_target_cmd },
                                if sc_fields.is_link { sc_fields.url.as_str() } else { sc_fields.exec.as_str() },
                            ),
                            (12, lbl_start_in, sc_fields.path.as_str()),
                            (13, lbl_comment, sc_fields.comment.as_str()),
                            (14, lbl_icon, sc_fields.icon.as_str()),
                        ];
                        for (fid, lbl, val) in fields_rows {
                            draw_text_top(&mut dlg.surf, text, lbl, px, y + sp(4, scale), val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            let r = (val_x, y, inp_w, inp_h);
                            draw_input_field_sel(&mut dlg.surf, text, &pal, r, val, focus_id == fid, field_all_selected, scale);
                            sc_rects.push((fid, r));
                            y += sp(34, scale);
                        }
                        if !sc_fields.is_link {
                            y += sp(4, scale);
                            dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                            y += sp(14, scale);
                            let run_term_lbl = i18n::tr("Run in terminal");
                            draw_checkbox(&mut dlg.surf, &pal, val_x, y + sp(1, scale), sc_fields.terminal, allow_mutate, scale);
                            draw_text_top(&mut dlg.surf, text, run_term_lbl, val_x + sp(22, scale), y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            let tw = text.measure_width(run_term_lbl, 12.0, scale, FontRole::UiRegular) + sp(28, scale);
                            sc_term_rect = Some((val_x, y - sp(2, scale), tw.max(sp(160, scale)), sp(22, scale)));
                        }
                    } else if is_symlink {
                        draw_text_top(&mut dlg.surf, text, lbl_target, px, y + sp(4, scale), val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        let r = (val_x, y, inp_w, inp_h);
                        draw_input_field_sel(&mut dlg.surf, text, &pal, r, &link_target_text, focus_id == 15, field_all_selected, scale);
                        sc_rects.push((15, r));
                        y += sp(36, scale);
                        let start_in = Path::new(&link_target_text)
                            .parent()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "/".into());
                        draw_text_top(&mut dlg.surf, text, lbl_start_in, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        let si_e = text.elide_right(&start_in, inp_w, 12.0, scale, FontRole::UiRegular);
                        draw_text_top(&mut dlg.surf, text, &si_e, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    }
                }
                PropTab::Permissions => {
                    let lbl_owner = i18n::tr("Owner:");
                    let lbl_group = i18n::tr("Group:");
                    let lbl_mode = i18n::tr("Mode:");
                    let row_lbls = [i18n::tr("Owner"), i18n::tr("Group"), i18n::tr("Others")];
                    let max_row_w = [lbl_owner, lbl_group, lbl_mode, row_lbls[0], row_lbls[1], row_lbls[2]]
                        .into_iter()
                        .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
                        .max()
                        .unwrap_or(0);
                    let col0 = px + (max_row_w + sp(14, scale)).max(sp(104, scale));
                    let val_x = col0;
                    let cur_mode_full = meta.as_ref().map(|m| (m.mode() & !0o777) | perm_bits).unwrap_or(perm_bits);
                    let cur_mode_str = item_ops::filemode_string(cur_mode_full);
                    draw_text_top(&mut dlg.surf, text, lbl_owner, px, y, val_x, 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &owner_name, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);
                    draw_text_top(&mut dlg.surf, text, lbl_group, px, y, val_x, 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &group_name, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);
                    draw_text_top(&mut dlg.surf, text, lbl_mode, px, y, val_x, 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        &format!("{cur_mode_str}  ({perm_bits:04o})"),
                        val_x,
                        y,
                        px + pw,
                        12.0,
                        scale,
                        FontRole::Mono,
                        pal.text,
                    );
                    y += sp(28, scale);
                    dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                    y += sp(14, scale);

                    let cols = [
                        i18n::tr("Read"),
                        i18n::tr("Write"),
                        if is_dir { i18n::tr("Open") } else { i18n::tr("Execute") },
                    ];
                    let col_step = ((px + pw - col0) / 3).max(sp(78, scale));
                    let col_x = [col0, col0 + col_step, col0 + col_step * 2];
                    for (ci, &cl) in cols.iter().enumerate() {
                        draw_text_top(&mut dlg.surf, text, cl, col_x[ci], y, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
                    }
                    y += sp(26, scale);
                    for ((who, shift), _) in row_lbls.into_iter().zip([6u32, 3u32, 0u32]).zip(0..3) {
                        draw_text_top(&mut dlg.surf, text, who, px, y, col_x[0] - sp(8, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                        for (ci, bit) in [4u32, 2u32, 1u32].iter().enumerate() {
                            let mask = bit << shift;
                            let checked = (perm_bits & mask) != 0;
                            draw_checkbox(&mut dlg.surf, &pal, col_x[ci] + sp(4, scale), y, checked, can_chmod, scale);
                            perm_cells.push((mask, (col_x[ci], y - sp(2, scale), sp(48, scale), sp(22, scale))));
                        }
                        y += sp(28, scale);
                    }
                    if !can_chmod {
                        draw_text_top(
                            &mut dlg.surf,
                            text,
                            i18n::tr("Only the file owner can modify permissions."),
                            px,
                            y + sp(8, scale),
                            px + pw,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            pal.dim,
                        );
                    }
                }
                PropTab::Sharing => {
                    draw_text_top(&mut dlg.surf, text, i18n::tr("Network File and Folder Sharing"), px, y, px + pw, 12.5, scale, FontRole::UiBold, pal.text);
                    let pe = text.elide_right(&current_path.display().to_string(), pw, 11.5, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, &pe, px, y + sp(26, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(&mut dlg.surf, text, i18n::tr("Share this folder on your private network with Samba."), px, y + sp(48, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.dim);
                    let adv_lbl = i18n::tr("Advanced Sharing...");
                    let bw = (text.measure_width(adv_lbl, 12.0, scale, FontRole::UiRegular) + sp(24, scale))
                        .max(sp(156, scale))
                        .min(pw);
                    let bh = sp(26, scale);
                    let sr = (px + pw - bw, y + sp(78, scale), bw, bh);
                    draw_button(&mut dlg.surf, text, &pal, sr, adv_lbl, hover_id == 41, false, true, scale);
                    dlg.surf.fill_rect(px, y + sp(118, scale), pw, t1, pal.rule);
                    share_rect = Some(sr);
                }
            }

            if !status_note.is_empty() {
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &status_note,
                    px,
                    body_y + body_h - sp(22, scale),
                    px + pw,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.note,
                );
            }

            draw_button(&mut dlg.surf, text, &pal, ok_r, ok_lbl, hover_id == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, &pal, cancel_r, cancel_lbl, hover_id == 2, false, true, scale);
            draw_button(&mut dlg.surf, text, &pal, apply_r, apply_lbl, hover_id == 3, false, is_dirty, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let apply_changes = |outcome: &mut PropertiesOutcome,
                             current_path: &mut PathBuf,
                             orig_name: &mut String,
                             orig_mode: &mut u32,
                             orig_desktop_fields: &mut DesktopEntryFields,
                             orig_link_target: &mut String,
                             name_text: &str,
                             perm_bits: u32,
                             sc_fields: &DesktopEntryFields,
                             link_target_text: &str|
         -> (String, bool) {
            if !single || !allow_mutate {
                return (String::new(), false);
            }
            let mut note = String::new();
            if can_chmod && perm_bits != *orig_mode {
                if let Ok(m) = fs::metadata(&*current_path) {
                    let mut p = m.permissions();
                    p.set_mode(perm_bits);
                    if fs::set_permissions(&*current_path, p).is_ok() {
                        *orig_mode = perm_bits;
                        outcome.perms_changed = true;
                        note = i18n::tr("Permissions updated.").into();
                    }
                }
            }
            if is_desktop && sc_fields != orig_desktop_fields
                && item_ops::write_desktop_entry_fields(current_path, sc_fields).is_ok() {
                    *orig_desktop_fields = sc_fields.clone();
                    outcome.shortcut_changed = true;
                    note = i18n::tr("Shortcut updated.").into();
                }
            if is_symlink {
                let nt = link_target_text.trim();
                if !nt.is_empty() && nt != orig_link_target.as_str() {
                    let tmp = current_path.with_extension(format!("lnk.{}.tmp", std::process::id()));
                    if std::os::unix::fs::symlink(nt, &tmp).is_ok() {
                        if fs::rename(&tmp, &*current_path).is_ok() {
                            *orig_link_target = nt.to_string();
                            outcome.shortcut_changed = true;
                            note = i18n::tr("Link target updated.").into();
                        } else {
                            let _ = fs::remove_file(&tmp);
                        }
                    }
                }
            }
            // A refused name keeps the dialog open with the reason (it used to close silently
            // with the old name, losing what was typed).
            let mut rename_failed = false;
            let desired = name_text.trim();
            if let Some(par) = current_path.parent().map(Path::to_path_buf) {
                match item_ops::plan_rename(&par, orig_name.as_str(), desired) {
                    item_ops::RenamePlan::Rename(dst) => {
                        if fs::rename(&*current_path, &dst).is_ok() {
                            outcome.renamed = Some((current_path.clone(), dst.clone()));
                            *current_path = dst;
                            *orig_name = desired.to_string();
                            note = i18n::tr("Renamed.").into();
                        } else {
                            note = format!("{}: '{desired}'.", i18n::tr("Could not rename"));
                            rename_failed = true;
                        }
                    }
                    item_ops::RenamePlan::Conflict { name, .. } => {
                        note = format!("'{name}' — {}", i18n::tr("This name is already in use"));
                        rename_failed = true;
                    }
                    item_ops::RenamePlan::Invalid(why) => {
                        note = why;
                        rename_failed = true;
                    }
                    item_ops::RenamePlan::Unchanged => {}
                }
            }
            (note, rename_failed)
        };

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return outcome;
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        if focus_id != 0 {
                            focus_id = 0;
                            need_draw = true;
                        } else {
                            drop(dlg);
                            repaint_parent();
                            return outcome;
                        }
                    } else if ks == XK_RETURN {
                        let (note, failed) = apply_changes(
                            &mut outcome,
                            &mut current_path,
                            &mut orig_name,
                            &mut orig_mode,
                            &mut orig_desktop_fields,
                            &mut orig_link_target,
                            &name_text,
                            perm_bits,
                            &sc_fields,
                            &link_target_text,
                        );
                        if failed {
                            status_note = note;
                            need_draw = true;
                            continue;
                        }
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if ks == XK_TAB && is_desktop && tab_kinds.get(active_tab) == Some(&PropTab::Shortcut) {
                        field_all_selected = false;
                        focus_id = match focus_id {
                            10 => 11,
                            11 => 12,
                            12 => 13,
                            13 => 14,
                            _ => 10,
                        };
                        need_draw = true;
                    } else if focus_id != 0 {
                        let target_buf: Option<&mut String> = match focus_id {
                            1 => Some(&mut name_text),
                            10 => Some(&mut sc_fields.name),
                            11 => Some(if sc_fields.is_link { &mut sc_fields.url } else { &mut sc_fields.exec }),
                            12 => Some(&mut sc_fields.path),
                            13 => Some(&mut sc_fields.comment),
                            14 => Some(&mut sc_fields.icon),
                            15 => Some(&mut link_target_text),
                            _ => None,
                        };
                        if let Some(buf) = target_buf {
                            let forbid: &[char] = if focus_id == 1 { &['/'] } else { &[] };
                            if edit_field_key(buf, &mut field_all_selected, &text_keys, kp.detail, u16::from(kp.state), forbid)
                                == FieldKey::Edited
                            {
                                need_draw = true;
                            }
                        }
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else if hit_rect(mx, my, apply_r) {
                        3
                    } else if openwith_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        40
                    } else if share_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        41
                    } else if sha_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        42
                    } else if md5_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        43
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    focus_id = 0;
                    field_all_selected = false;
                    if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if hit_rect(mx, my, ok_r) {
                        let (note, failed) = apply_changes(
                            &mut outcome,
                            &mut current_path,
                            &mut orig_name,
                            &mut orig_mode,
                            &mut orig_desktop_fields,
                            &mut orig_link_target,
                            &name_text,
                            perm_bits,
                            &sc_fields,
                            &link_target_text,
                        );
                        if failed {
                            status_note = note;
                            need_draw = true;
                            continue;
                        }
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if hit_rect(mx, my, apply_r) && is_dirty {
                        (status_note, _) = apply_changes(
                            &mut outcome,
                            &mut current_path,
                            &mut orig_name,
                            &mut orig_mode,
                            &mut orig_desktop_fields,
                            &mut orig_link_target,
                            &name_text,
                            perm_bits,
                            &sc_fields,
                            &link_target_text,
                        );
                        need_draw = true;
                    } else if let Some(ti) = tab_rects.iter().position(|&r| hit_rect(mx, my, r)) {
                        active_tab = ti;
                        status_note.clear();
                        need_draw = true;
                    } else if single && tab_kinds.get(active_tab) == Some(&PropTab::General) && hit_rect(mx, my, name_rect) {
                        focus_id = 1;
                        need_draw = true;
                    } else if single && can_chmod && hit_rect(mx, my, ro_rect) {
                        if (perm_bits & 0o222) == 0 {
                            perm_bits |= 0o200;
                        } else {
                            perm_bits &= !0o222;
                        }
                        need_draw = true;
                    } else if single && can_chmod && hit_rect(mx, my, exec_rect) {
                        if (perm_bits & 0o111) == 0 {
                            perm_bits |= 0o111;
                        } else {
                            perm_bits &= !0o111;
                        }
                        need_draw = true;
                    } else if openwith_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if let Some((_, cmd)) = open_apps.first() {
                            let _ = item_ops::launch_command_with_path(cmd, &current_path);
                        }
                    } else if sha_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        sha256_str = calculating_label().into();
                        sha_job = Some(ChecksumJob::start(&current_path, "sha256"));
                        need_draw = true;
                    } else if md5_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        md5_str = calculating_label().into();
                        md5_job = Some(ChecksumJob::start(&current_path, "md5"));
                        need_draw = true;
                    } else if share_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if item_ops::launch_sharing(&current_path, true) {
                            status_note = i18n::tr("Opened Folder Sharing.").into();
                        } else {
                            status_note = i18n::tr("Folder Sharing helper is not installed.").into();
                        }
                        need_draw = true;
                    } else if sc_term_rect.is_some_and(|r| hit_rect(mx, my, r)) && allow_mutate {
                        sc_fields.terminal = !sc_fields.terminal;
                        need_draw = true;
                    } else {
                        for &(fid, r) in &sc_rects {
                            if hit_rect(mx, my, r) {
                                focus_id = fid;
                                need_draw = true;
                                break;
                            }
                        }
                        if can_chmod {
                            for &(mask, r) in &perm_cells {
                                if hit_rect(mx, my, r) {
                                    perm_bits ^= mask;
                                    need_draw = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 2. Real Recycle Bin Properties Dialog (1:1 Policy + Confirm + Empty)
// ---------------------------------------------------------------------------

const MAX_TRASH_MB: u32 = 1_048_576;
const DEFAULT_TRASH_MB: u32 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecycleBinPolicy {
    max_mb: u32,
    immediate: bool,
    confirm_trash: bool,
}

fn explorer_config_path() -> PathBuf {
    paths::app_dir(XdgKind::Config, "explorer")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("explorer"))
        .join("config.json")
}

fn load_recycle_bin_policy(cfg_path: &Path) -> RecycleBinPolicy {
    let data = config::read(cfg_path);
    let max_mb = config::get_in(&data, "trash_limits.home.max_mb")
        .and_then(Value::as_u64)
        .map(|v| v.clamp(1, u64::from(MAX_TRASH_MB)) as u32)
        .unwrap_or(DEFAULT_TRASH_MB);
    let immediate = config::get_in(&data, "trash_limits.home.immediate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let confirm_trash = config::get_in(&data, "confirm_trash")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    RecycleBinPolicy {
        max_mb,
        immediate,
        confirm_trash,
    }
}

fn save_recycle_bin_policy(cfg_path: &Path, pol: &RecycleBinPolicy) -> Result<(), String> {
    let mut changes = Map::new();
    let clamped_mb = pol.max_mb.clamp(1, MAX_TRASH_MB);
    changes.insert("trash_limits.home.max_mb".into(), json!(clamped_mb));
    changes.insert("trash_limits.home.immediate".into(), json!(pol.immediate));
    changes.insert("confirm_trash".into(), json!(pol.confirm_trash));
    config::merge_write(cfg_path, &changes, &[], false).map(|_| ())
}

fn parse_mb_or(raw: &str, fallback: u32) -> u32 {
    raw.trim()
        .parse::<u32>()
        .ok()
        .map(|v| v.clamp(1, MAX_TRASH_MB))
        .unwrap_or_else(|| fallback.clamp(1, MAX_TRASH_MB))
}

/// Real Recycle Bin Properties modal. Returns `true` if user emptied the Recycle Bin.
#[allow(clippy::too_many_arguments)]
pub fn show_recycle_bin_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    explorer_icons: Option<&Path>,
    folder_style: &str,
    scale: f32,
    allow_mutate: bool,
    on_empty_trash: &mut dyn FnMut() -> mpsc::Receiver<()>,
    repaint_parent: &mut dyn FnMut(),
) -> bool {
    let pal = DlgPalette::current();
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Recycle Bin Properties"),
        480,
        430,
        scale,
    ) else {
        return false;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    // Counting and emptying run on worker threads; `None` = still counting
    let start_stats = || {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (n, bytes, _) = item_ops::trash_stats();
            let _ = tx.send((n, bytes));
        });
        rx
    };
    let mut stats_rx = start_stats();
    let mut stats: Option<(usize, u64)> = None;
    let mut emptying: Option<mpsc::Receiver<()>> = None;
    let trash_dir = paths::xdg_base(XdgKind::Data).join("Trash");
    let cfg_path = explorer_config_path();
    let mut pol = load_recycle_bin_policy(&cfg_path);
    let mut mb_text = pol.max_mb.to_string();
    let mut mb_focused = false;
    let mut dirty = false;
    let mut emptied = false;
    let mut status_note = String::new();
    // Hover IDs: 1=OK, 2=Cancel, 3=Apply, 4=Empty, 5=Minus, 6=Plus
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    let apply_policy = |pol: &mut RecycleBinPolicy, mb_text: &mut String, dirty: &mut bool, status: &mut String| {
        pol.max_mb = parse_mb_or(mb_text, pol.max_mb);
        *mb_text = pol.max_mb.to_string();
        if !allow_mutate {
            *status = i18n::tr("Read-only session.").into();
            return;
        }
        match save_recycle_bin_policy(&cfg_path, pol) {
            Ok(()) => {
                *dirty = false;
                *status = i18n::tr("Settings saved.").into();
            }
            Err(e) => {
                *status = format!("{} {e}", i18n::tr("Error:"));
            }
        }
    };

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);

        let header_h = sp(44, scale);
        let stats_y = pad + header_h + sp(12, scale);
        let line_step = sp(22, scale);
        let sec_rule_y = stats_y + line_step * 3 + sp(6, scale);
        let sec_head_y = sec_rule_y + sp(12, scale);
        let radio1_y = sec_head_y + sp(24, scale);
        let ctrl_y = radio1_y + sp(26, scale);
        let ctrl_h = sp(24, scale);
        let ctrl_x = pad + sp(22, scale);
        let step_w = sp(28, scale);
        let minus_r = (ctrl_x, ctrl_y, step_w, ctrl_h);
        let mb_inp_r = (minus_r.0 + minus_r.2 + sp(6, scale), ctrl_y, sp(104, scale), ctrl_h);
        let plus_r = (mb_inp_r.0 + mb_inp_r.2 + sp(6, scale), ctrl_y, step_w, ctrl_h);

        let radio1_r = (pad, radio1_y - sp(2, scale), w - pad * 2, sp(22, scale));
        let radio2_y = ctrl_y + ctrl_h + sp(12, scale);
        let radio2_r = (pad, radio2_y - sp(2, scale), w - pad * 2, sp(36, scale));
        let confirm_rule_y = radio2_y + sp(40, scale);
        let confirm_y = confirm_rule_y + sp(12, scale);
        let confirm_r = (pad, confirm_y - sp(2, scale), w - pad * 2, sp(24, scale));
        let empty_y = confirm_y + sp(30, scale);

        let empty_lbl = i18n::tr("Empty Recycle Bin");
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let apply_lbl = i18n::tr("Apply");
        let empty_w = (text.measure_width(empty_lbl, 12.0, scale, FontRole::UiRegular) + sp(22, scale))
            .max(sp(148, scale))
            .min(w - pad * 2);
        let btn_h = sp(26, scale);
        let btn_w = [ok_lbl, cancel_lbl, apply_lbl]
            .into_iter()
            .map(|lbl| text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + sp(20, scale))
            .max()
            .unwrap_or(0)
            .max(sp(78, scale))
            .min((w - pad * 2 - sp(16, scale)) / 3);
        let btn_y = h - sp(38, scale);
        let empty_r = (pad, empty_y, empty_w, btn_h);
        let apply_r = (w - pad - btn_w, btn_y, btn_w, btn_h);
        let cancel_r = (apply_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);

        if let Ok(fresh) = stats_rx.try_recv() {
            stats = Some(fresh);
            need_draw = true;
        }
        if emptying
            .as_ref()
            .is_some_and(|rx| !matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            emptying = None;
            stats_rx = start_stats();
            status_note = i18n::tr("Recycle Bin emptied.").into();
            need_draw = true;
        }
        let count = stats.map_or(0, |(n, _)| n);
        let can_empty = count > 0 && allow_mutate && emptying.is_none();

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            // Header
            let ic_pix = load_desktop_icon(
                icons,
                explorer_icons,
                folder_style,
                count > 0,
                false,
                Some("::trash"),
                false,
                None,
                false,
                None,
                sp(32, scale) as u32,
            )
            .cloned();
            if let Some(ref pix) = ic_pix {
                blit_icon_centered_alpha(&mut dlg.surf, pad, pad, sp(32, scale), pix, 255);
            }
            draw_text_top(&mut dlg.surf, text, i18n::tr("Recycle Bin"), pad + sp(44, scale), pad + sp(2, scale), w - pad, 14.0, scale, FontRole::UiBold, pal.text);
            draw_text_top(&mut dlg.surf, text, i18n::tr("System Folder"), pad + sp(44, scale), pad + sp(21, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
            dlg.surf.fill_rect(pad, pad + header_h, w - pad * 2, t1, pal.rule);

            // Current stats
            let lbl_contains = i18n::tr("Contains:");
            let lbl_total = i18n::tr("Total size:");
            let lbl_location = i18n::tr("Location:");
            let max_lbl_w = [lbl_contains, lbl_total, lbl_location]
                .into_iter()
                .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let val_x = pad + (max_lbl_w + sp(12, scale)).clamp(sp(96, scale), sp(185, scale));
            let items_lbl = i18n::tr("items");
            let item_word = if count == 1 {
                i18n::tr_dyn("item")
            } else {
                std::borrow::Cow::Borrowed(items_lbl)
            };
            let (count_str, sz_str) = match stats {
                Some((_, bytes)) => (
                    format!("{count} {item_word}"),
                    format!("{} ({})", item_ops::fmt_size(bytes), item_ops::fmt_bytes_full(bytes)),
                ),
                None => (calculating_label().to_string(), calculating_label().to_string()),
            };
            draw_text_top(&mut dlg.surf, text, lbl_contains, pad, stats_y, val_x, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_text_top(&mut dlg.surf, text, &count_str, val_x, stats_y, w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            draw_text_top(&mut dlg.surf, text, lbl_total, pad, stats_y + line_step, val_x, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_text_top(&mut dlg.surf, text, &sz_str, val_x, stats_y + line_step, w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            let loc = trash_dir.display().to_string();
            let loc_e = text.elide_right(&loc, w - pad - val_x, 11.5, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, lbl_location, pad, stats_y + line_step * 2, val_x, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_text_top(&mut dlg.surf, text, &loc_e, val_x, stats_y + line_step * 2, w - pad, 11.5, scale, FontRole::UiRegular, pal.text);

            // Settings section
            dlg.surf.fill_rect(pad, sec_rule_y, w - pad * 2, t1, pal.rule);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Settings for selected location"), pad, sec_head_y, w - pad, 12.0, scale, FontRole::UiBold, pal.text);

            // Radio 1: Custom size
            let custom_en = !pol.immediate;
            draw_radio(&mut dlg.surf, &pal, pad, radio1_y + sp(1, scale), custom_en, true, scale);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Custom size — Maximum size (MB):"),
                ctrl_x,
                radio1_y,
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Numeric size stepper (- [ 4096 ] +)
            draw_button(&mut dlg.surf, text, &pal, minus_r, "-", hover_id == 5 && custom_en, false, custom_en, scale);
            if custom_en {
                draw_input_field(&mut dlg.surf, text, &pal, mb_inp_r, &mb_text, mb_focused, scale);
            } else {
                dlg.surf.fill_rect(mb_inp_r.0, mb_inp_r.1, mb_inp_r.2, mb_inp_r.3, pal.btn);
                dlg.surf.stroke_rect(mb_inp_r.0, mb_inp_r.1, mb_inp_r.2, mb_inp_r.3, t1, pal.rule);
                let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                let by = mb_inp_r.1 + (mb_inp_r.3 + asc - desc) / 2;
                dlg.surf.draw_text(
                    text,
                    mb_inp_r.0 + sp(6, scale),
                    by,
                    mb_inp_r.0 + mb_inp_r.2 - sp(4, scale),
                    &mb_text,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.disabled,
                );
            }
            draw_button(&mut dlg.surf, text, &pal, plus_r, "+", hover_id == 6 && custom_en, false, custom_en, scale);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("MB"),
                plus_r.0 + plus_r.2 + sp(8, scale),
                ctrl_y + sp(4, scale),
                w - pad,
                11.0,
                scale,
                FontRole::UiRegular,
                if custom_en { pal.dim } else { pal.disabled },
            );

            // Radio 2: Immediate delete (2 crisp lines so never clipped)
            draw_radio(&mut dlg.surf, &pal, pad, radio2_y + sp(2, scale), pol.immediate, true, scale);
            let r2_l1 = text.elide_right(
                i18n::tr("Don't move files to the Recycle Bin."),
                w - pad - ctrl_x,
                11.5,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &r2_l1,
                ctrl_x,
                radio2_y,
                w - pad,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let r2_l2 = text.elide_right(
                i18n::tr("Remove files immediately when deleted."),
                w - pad - ctrl_x,
                11.5,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &r2_l2,
                ctrl_x,
                radio2_y + sp(16, scale),
                w - pad,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Delete confirmation checkbox
            dlg.surf.fill_rect(pad, confirm_rule_y, w - pad * 2, t1, pal.rule);
            draw_checkbox(&mut dlg.surf, &pal, pad, confirm_y + sp(2, scale), pol.confirm_trash, true, scale);
            let conf_el = text.elide_right(
                i18n::tr("Display delete confirmation dialog"),
                w - pad - ctrl_x,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &conf_el,
                ctrl_x,
                confirm_y,
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Empty Recycle Bin action + status note on same row
            draw_button(&mut dlg.surf, text, &pal, empty_r, empty_lbl, hover_id == 4, false, can_empty, scale);
            if !status_note.is_empty() {
                let note_x = empty_r.0 + empty_r.2 + sp(12, scale);
                let note_e = text.elide_right(&status_note, w - pad - note_x, 11.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &note_e, note_x, empty_y + sp(5, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.note);
            }

            // Bottom OK / Cancel / Apply row
            dlg.surf.fill_rect(pad, btn_y - sp(12, scale), w - pad * 2, t1, pal.rule);
            draw_button(&mut dlg.surf, text, &pal, ok_r, ok_lbl, hover_id == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, &pal, cancel_r, cancel_lbl, hover_id == 2, false, true, scale);
            draw_button(&mut dlg.surf, text, &pal, apply_r, apply_lbl, hover_id == 3, false, dirty && allow_mutate, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return emptied;
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return emptied;
                    } else if ks == XK_RETURN {
                        if dirty {
                            apply_policy(&mut pol, &mut mb_text, &mut dirty, &mut status_note);
                        }
                        drop(dlg);
                        repaint_parent();
                        return emptied;
                    } else if mb_focused && !pol.immediate {
                        if ks == XK_BACKSPACE {
                            mb_text.pop();
                            pol.max_mb = parse_mb_or(&mb_text, pol.max_mb);
                            dirty = true;
                            need_draw = true;
                        } else if ks == XK_UP {
                            pol.max_mb = pol.max_mb.saturating_add(256).min(MAX_TRASH_MB);
                            mb_text = pol.max_mb.to_string();
                            dirty = true;
                            need_draw = true;
                        } else if ks == XK_DOWN {
                            pol.max_mb = pol.max_mb.saturating_sub(256).max(1);
                            mb_text = pol.max_mb.to_string();
                            dirty = true;
                            need_draw = true;
                        } else {
                            let shift = (u16::from(kp.state) & 1) != 0;
                            let sym = pkeys.shifted_keysym(kp.detail, shift);
                            let digit = if (0x30..=0x39).contains(&sym) {
                                Some((sym as u8) as char)
                            } else if (0xffb0..=0xffb9).contains(&sym) {
                                Some(((sym - 0xffb0 + 0x30) as u8) as char)
                            } else {
                                None
                            };
                            if let Some(ch) = digit {
                                if mb_text.len() < 7 {
                                    mb_text.push(ch);
                                    pol.max_mb = parse_mb_or(&mb_text, pol.max_mb);
                                    dirty = true;
                                    need_draw = true;
                                }
                            }
                        }
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else if hit_rect(mx, my, apply_r) {
                        3
                    } else if hit_rect(mx, my, empty_r) {
                        4
                    } else if hit_rect(mx, my, minus_r) {
                        5
                    } else if hit_rect(mx, my, plus_r) {
                        6
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    let shift = (u16::from(bp.state) & 1) != 0;
                    if hit_rect(mx, my, ok_r) {
                        if dirty {
                            apply_policy(&mut pol, &mut mb_text, &mut dirty, &mut status_note);
                        }
                        drop(dlg);
                        repaint_parent();
                        return emptied;
                    } else if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return emptied;
                    } else if hit_rect(mx, my, apply_r) && dirty && allow_mutate {
                        apply_policy(&mut pol, &mut mb_text, &mut dirty, &mut status_note);
                        need_draw = true;
                    } else if hit_rect(mx, my, empty_r) && can_empty && emptying.is_none() {
                        emptying = Some(on_empty_trash());
                        emptied = true;
                        status_note = "Emptying the Recycle Bin...".into();
                        need_draw = true;
                    } else if hit_rect(mx, my, radio1_r) {
                        if pol.immediate {
                            pol.immediate = false;
                            dirty = true;
                        }
                        mb_focused = true;
                        need_draw = true;
                    } else if hit_rect(mx, my, radio2_r) {
                        if !pol.immediate {
                            pol.immediate = true;
                            dirty = true;
                        }
                        mb_focused = false;
                        need_draw = true;
                    } else if hit_rect(mx, my, minus_r) && !pol.immediate {
                        let cur = parse_mb_or(&mb_text, pol.max_mb);
                        let step = if shift {
                            1024
                        } else if cur > 512 {
                            256
                        } else {
                            64
                        };
                        pol.max_mb = cur.saturating_sub(step).max(1);
                        mb_text = pol.max_mb.to_string();
                        mb_focused = true;
                        dirty = true;
                        need_draw = true;
                    } else if hit_rect(mx, my, plus_r) && !pol.immediate {
                        let cur = parse_mb_or(&mb_text, pol.max_mb);
                        let step = if shift { 1024 } else { 256 };
                        pol.max_mb = cur.saturating_add(step).min(MAX_TRASH_MB);
                        mb_text = pol.max_mb.to_string();
                        mb_focused = true;
                        dirty = true;
                        need_draw = true;
                    } else if hit_rect(mx, my, mb_inp_r) && !pol.immediate {
                        mb_focused = true;
                        need_draw = true;
                    } else if hit_rect(mx, my, confirm_r) {
                        pol.confirm_trash = !pol.confirm_trash;
                        mb_focused = false;
                        dirty = true;
                        need_draw = true;
                    } else if mb_focused {
                        mb_focused = false;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 3. Quick Look Preview Modal (`Ctrl+Space`)
// ---------------------------------------------------------------------------

enum QuickLookBody {
    Image { pix: IconPixmap, dims: String },
    Text { lines: Vec<String> },
    Archive { summary: String, lines: Vec<String> },
    Generic { details: Vec<(String, String)> },
}

fn build_quick_look_body(path: &Path, icons: &mut IconLoader, max_img_px: u32) -> QuickLookBody {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("File");
    let ext = item_ops::ext_of(name);
    let meta = fs::metadata(path).ok();

    if item_ops::is_image_ext(&ext) {
        if let Some(s) = path.to_str() {
            if let Some(pix) = icons.load(s, max_img_px) {
                let dims = format!("{} × {} px", pix.w, pix.h);
                return QuickLookBody::Image {
                    pix: pix.clone(),
                    dims,
                };
            }
        }
    }

    if item_ops::is_archive_name(name) {
        if let Some((summary, lines)) = item_ops::list_archive_preview(path) {
            return QuickLookBody::Archive { summary, lines };
        }
    }

    if let Ok(mut f) = fs::File::open(path) {
        let mut buf = Vec::with_capacity(65536);
        let _ = f.by_ref().take(65536).read_to_end(&mut buf);
        let looks_binary = buf.iter().take(512).any(|&b| b == 0);
        if !looks_binary && (item_ops::is_text_like(path) || std::str::from_utf8(&buf).is_ok()) {
            let txt = String::from_utf8_lossy(&buf);
            let lines: Vec<String> = txt
                .lines()
                .take(400)
                .map(|l| l.replace('\t', "    "))
                .collect();
            return QuickLookBody::Text { lines };
        }
    }

    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let mut details = vec![
        (i18n::tr("Name").into(), name.to_string()),
        (i18n::tr("Type").into(), item_ops::type_name(name, is_dir)),
        (
            i18n::tr("Location").into(),
            path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
        ),
    ];
    if let Some(m) = meta {
        if !is_dir {
            details.push((
                i18n::tr("Size").into(),
                format!("{} ({})", item_ops::fmt_size(m.len()), item_ops::fmt_bytes_full(m.len())),
            ));
        }
        details.push((i18n::tr("Modified").into(), item_ops::fmt_mtime(m.mtime())));
        details.push((i18n::tr("Permissions").into(), item_ops::filemode_string(m.mode())));
    }
    let rating = item_ops::get_rating(path);
    if rating > 0 {
        details.push((i18n::tr("Rating").into(), "★".repeat(rating as usize)));
    }
    QuickLookBody::Generic { details }
}

/// Instant Quick Look preview modal (`Ctrl+Space`). Returns `Some(path)` if user clicks `Open`.
#[allow(clippy::too_many_arguments)]
pub fn show_quick_look_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    explorer_icons: Option<&Path>,
    folder_style: &str,
    scale: f32,
    paths_list: &[PathBuf],
    start_idx: usize,
    repaint_parent: &mut dyn FnMut(),
) -> Option<PathBuf> {
    if paths_list.is_empty() {
        return None;
    }
    let pal = DlgPalette::current();
    let mut idx = start_idx.min(paths_list.len() - 1);
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Quick Look"),
        680,
        520,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let max_img_px = sp(420, scale) as u32;
    let mut body = build_quick_look_body(&paths_list[idx], icons, max_img_px);
    let mut scroll: usize = 0;
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let cur_path = &paths_list[idx];
        let fname = cur_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(i18n::tr("File"));
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let hdr_h = sp(34, scale);
        let ftr_h = sp(44, scale);
        let body_y = hdr_h + pad / 2;
        let body_h = h - body_y - ftr_h - pad / 2;
        let open_lbl = i18n::tr("Open");
        let close_lbl = i18n::tr("Close");
        let prev_lbl = i18n::tr("< Prev");
        let next_lbl = i18n::tr("Next >");
        let btn_w = [open_lbl, close_lbl]
            .into_iter()
            .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular) + sp(20, scale))
            .max()
            .unwrap_or(0)
            .max(sp(86, scale));
        let nav_w = [prev_lbl, next_lbl]
            .into_iter()
            .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular) + sp(20, scale))
            .max()
            .unwrap_or(0)
            .max(sp(70, scale));
        let btn_h = sp(26, scale);
        let btn_y = h - pad - btn_h;
        let close_r = (w - pad - btn_w, btn_y, btn_w, btn_h);
        let open_r = (close_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);
        let prev_r = (pad, btn_y, nav_w, btn_h);
        let next_r = (prev_r.0 + prev_r.2 + sp(6, scale), btn_y, nav_w, btn_h);

        if need_draw {
            need_draw = false;
            window_geom::set_window_title(conn, dlg.win, &format!("{} — {fname}", i18n::tr("Quick Look")));
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            dlg.surf.fill_rect(0, 0, w, hdr_h, pal.tabrow);
            dlg.surf.fill_rect(0, hdr_h - t1, w, t1, pal.rule);

            let hdr_e = text.elide_right(fname, w - pad * 2 - sp(80, scale), 13.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &hdr_e, pad, sp(8, scale), w - pad - sp(70, scale), 13.0, scale, FontRole::UiBold, pal.text);
            let counter = format!("{} / {}", idx + 1, paths_list.len());
            let cw = text.measure_width(&counter, 11.0, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &counter, w - pad - cw, sp(10, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);

            dlg.surf.fill_rect(pad, body_y, w - pad * 2, body_h, pal.field);
            dlg.surf.stroke_rect(pad, body_y, w - pad * 2, body_h, t1, pal.border);

            match &body {
                QuickLookBody::Image { pix, dims } => {
                    blit_icon_centered_alpha(
                        &mut dlg.surf,
                        pad,
                        body_y,
                        (w - pad * 2).min(body_h - sp(22, scale)),
                        pix,
                        255,
                    );
                    let dw = text.measure_width(dims, 11.0, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, dims, (w - dw) / 2, body_y + body_h - sp(20, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
                }
                QuickLookBody::Text { lines } => {
                    let lh = sp(18, scale);
                    let vis = ((body_h - sp(12, scale)) / lh).max(1) as usize;
                    let max_sc = lines.len().saturating_sub(vis);
                    if scroll > max_sc {
                        scroll = max_sc;
                    }
                    let mut ly = body_y + sp(6, scale);
                    for (ln_i, line) in lines.iter().enumerate().skip(scroll).take(vis) {
                        let num = format!("{:>4} ", ln_i + 1);
                        draw_text_top(&mut dlg.surf, text, &num, pad + sp(6, scale), ly, pad + sp(50, scale), 11.0, scale, FontRole::Mono, pal.dim);
                        let le = text.elide_right(line, w - pad * 2 - sp(58, scale), 11.0, scale, FontRole::Mono);
                        draw_text_top(&mut dlg.surf, text, &le, pad + sp(48, scale), ly, w - pad - sp(6, scale), 11.0, scale, FontRole::Mono, pal.text);
                        ly += lh;
                    }
                }
                QuickLookBody::Archive { summary, lines } => {
                    draw_text_top(&mut dlg.surf, text, summary, pad + sp(10, scale), body_y + sp(8, scale), w - pad - sp(10, scale), 11.5, scale, FontRole::UiBold, pal.text);
                    dlg.surf.fill_rect(pad + t1, body_y + sp(28, scale), w - pad * 2 - t1 * 2, t1, pal.rule);
                    let lh = sp(18, scale);
                    let vis = ((body_h - sp(38, scale)) / lh).max(1) as usize;
                    let max_sc = lines.len().saturating_sub(vis);
                    if scroll > max_sc {
                        scroll = max_sc;
                    }
                    let mut ly = body_y + sp(34, scale);
                    for line in lines.iter().skip(scroll).take(vis) {
                        let le = text.elide_right(line, w - pad * 2 - sp(20, scale), 11.0, scale, FontRole::Mono);
                        draw_text_top(&mut dlg.surf, text, &le, pad + sp(10, scale), ly, w - pad - sp(8, scale), 11.0, scale, FontRole::Mono, pal.text);
                        ly += lh;
                    }
                }
                QuickLookBody::Generic { details } => {
                    let is_dir = cur_path.is_dir();
                    if let Some(pix) = load_desktop_icon(
                        icons,
                        explorer_icons,
                        folder_style,
                        false,
                        true,
                        None,
                        is_dir,
                        None,
                        false,
                        Some(cur_path),
                        sp(64, scale) as u32,
                    )
                    .cloned()
                    {
                        blit_icon_centered_alpha(&mut dlg.surf, pad + sp(20, scale), body_y + sp(20, scale), sp(64, scale), &pix, 255);
                    }
                    let mut ly = body_y + sp(24, scale);
                    let lx = pad + sp(104, scale);
                    let max_kw = details
                        .iter()
                        .map(|(k, _)| text.measure_width(&format!("{k}:"), 12.0, scale, FontRole::UiRegular))
                        .max()
                        .unwrap_or(0);
                    let vx = lx + (max_kw + sp(14, scale)).clamp(sp(96, scale), sp(190, scale));
                    for (k, v) in details {
                        draw_text_top(&mut dlg.surf, text, &format!("{k}:"), lx, ly, vx - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        let ve = text.elide_right(v, w - pad - vx - sp(12, scale), 12.0, scale, FontRole::UiRegular);
                        draw_text_top(&mut dlg.surf, text, &ve, vx, ly, w - pad - sp(10, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                        ly += sp(24, scale);
                    }
                }
            }

            if paths_list.len() > 1 {
                draw_button(&mut dlg.surf, text, &pal, prev_r, prev_lbl, hover_id == 1, false, idx > 0, scale);
                draw_button(&mut dlg.surf, text, &pal, next_r, next_lbl, hover_id == 2, false, idx + 1 < paths_list.len(), scale);
            }
            draw_button(&mut dlg.surf, text, &pal, open_r, open_lbl, hover_id == 3, true, true, scale);
            draw_button(&mut dlg.surf, text, &pal, close_r, close_lbl, hover_id == 4, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if paths_list.len() > 1 && hit_rect(mx, my, prev_r) {
                        1
                    } else if paths_list.len() > 1 && hit_rect(mx, my, next_r) {
                        2
                    } else if hit_rect(mx, my, open_r) {
                        3
                    } else if hit_rect(mx, my, close_r) {
                        4
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win => {
                    // 1 row per event: the 3x wheel driver sends 3 events per notch
                    if matches!(bp.detail, 4..=7) {
                        match bp.detail {
                            4 => scroll = scroll.saturating_sub(1),
                            5 => scroll += 1,
                            _ => {}
                        }
                        need_draw = true;
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, close_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if hit_rect(mx, my, open_r) {
                        let out = paths_list[idx].clone();
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if paths_list.len() > 1 && hit_rect(mx, my, prev_r) && idx > 0 {
                        idx -= 1;
                        scroll = 0;
                        body = build_quick_look_body(&paths_list[idx], icons, max_img_px);
                        need_draw = true;
                    } else if paths_list.len() > 1 && hit_rect(mx, my, next_r) && idx + 1 < paths_list.len() {
                        idx += 1;
                        scroll = 0;
                        body = build_quick_look_body(&paths_list[idx], icons, max_img_px);
                        need_draw = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE || ks == 0x20 {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN {
                        let out = paths_list[idx].clone();
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if ks == XK_LEFT && idx > 0 {
                        idx -= 1;
                        scroll = 0;
                        body = build_quick_look_body(&paths_list[idx], icons, max_img_px);
                        need_draw = true;
                    } else if ks == XK_RIGHT && idx + 1 < paths_list.len() {
                        idx += 1;
                        scroll = 0;
                        body = build_quick_look_body(&paths_list[idx], icons, max_img_px);
                        need_draw = true;
                    } else if ks == XK_UP {
                        scroll = scroll.saturating_sub(3);
                        need_draw = true;
                    } else if ks == XK_DOWN {
                        scroll += 3;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 4. Checksums Modal (SHA-256 / MD5)
// ---------------------------------------------------------------------------

/// Compute and display SHA-256 and MD5 checksums. Returns `Some(hash_to_copy)` if a Copy button was clicked.
#[allow(clippy::too_many_arguments)]
pub fn show_checksums_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    path: &Path,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let pal = DlgPalette::current();
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(i18n::tr("File"));
    // Hashing a multi-GB file takes minutes: never on the desktop's X11 thread
    let jobs = [
        ChecksumJob::start(path, "sha256"),
        ChecksumJob::start(path, "md5"),
    ];
    let mut sums: [Option<Result<String, String>>; 2] = [None, None];
    let shown = |s: &Option<Result<String, String>>| match s {
        None => calculating_label().to_string(),
        Some(Ok(h)) => h.clone(),
        Some(Err(e)) => format!("{} {e}", i18n::tr("Error:")),
    };
    let ready = |s: &Option<Result<String, String>>| matches!(s, Some(Ok(_)));
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        &format!("{} — {fname}", i18n::tr("Checksums")),
        560,
        224,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let btn_h = sp(26, scale);
        let btn_y = h - sp(38, scale);
        let copy_sha_lbl = i18n::tr("Copy SHA-256");
        let copy_md5_lbl = i18n::tr("Copy MD5");
        let close_lbl = i18n::tr("Close");
        let close_bw = (text.measure_width(close_lbl, 12.0, scale, FontRole::UiRegular) + sp(22, scale))
            .max(sp(84, scale));
        let sha_bw = (text.measure_width(copy_sha_lbl, 12.0, scale, FontRole::UiRegular) + sp(22, scale))
            .max(sp(116, scale));
        let md5_bw = (text.measure_width(copy_md5_lbl, 12.0, scale, FontRole::UiRegular) + sp(22, scale))
            .max(sp(96, scale));
        let close_r = (w - pad - close_bw, btn_y, close_bw, btn_h);
        let copy_sha_r = (pad, btn_y, sha_bw, btn_h);
        let copy_md5_r = (copy_sha_r.0 + copy_sha_r.2 + sp(8, scale), btn_y, md5_bw, btn_h);

        for (sum, job) in sums.iter_mut().zip(&jobs) {
            if let Some(res) = job.poll() {
                *sum = Some(res);
                need_draw = true;
            }
        }

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            let fe = text.elide_right(fname, w - pad * 2, 13.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &fe, pad, y, w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            y += sp(28, scale);
            dlg.surf.fill_rect(pad, y, w - pad * 2, t1, pal.rule);
            y += sp(12, scale);

            draw_text_top(&mut dlg.surf, text, "SHA-256", pad, y, w - pad, 11.0, scale, FontRole::UiBold, pal.dim);
            y += sp(18, scale);
            let se = text.elide_right(&shown(&sums[0]), w - pad * 2, 11.0, scale, FontRole::Mono);
            draw_text_top(&mut dlg.surf, text, &se, pad, y, w - pad, 11.0, scale, FontRole::Mono, pal.text);
            y += sp(26, scale);

            draw_text_top(&mut dlg.surf, text, "MD5", pad, y, w - pad, 11.0, scale, FontRole::UiBold, pal.dim);
            y += sp(18, scale);
            let me = text.elide_right(&shown(&sums[1]), w - pad * 2, 11.0, scale, FontRole::Mono);
            draw_text_top(&mut dlg.surf, text, &me, pad, y, w - pad, 11.0, scale, FontRole::Mono, pal.text);

            dlg.surf.fill_rect(pad, btn_y - sp(12, scale), w - pad * 2, t1, pal.rule);
            draw_button(&mut dlg.surf, text, &pal, copy_sha_r, copy_sha_lbl, hover_id == 1, false, ready(&sums[0]), scale);
            draw_button(&mut dlg.surf, text, &pal, copy_md5_r, copy_md5_lbl, hover_id == 2, false, ready(&sums[1]), scale);
            draw_button(&mut dlg.surf, text, &pal, close_r, close_lbl, hover_id == 3, true, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, copy_sha_r) {
                        1
                    } else if hit_rect(mx, my, copy_md5_r) {
                        2
                    } else if hit_rect(mx, my, close_r) {
                        3
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, copy_sha_r) {
                        if let Some(Ok(hash)) = sums[0].take_if(|s| s.is_ok()) {
                            drop(dlg);
                            repaint_parent();
                            return Some(hash);
                        }
                    } else if hit_rect(mx, my, copy_md5_r) {
                        if let Some(Ok(hash)) = sums[1].take_if(|s| s.is_ok()) {
                            drop(dlg);
                            repaint_parent();
                            return Some(hash);
                        }
                    } else if hit_rect(mx, my, close_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 5. Generic Destination / Command Prompt Modal
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_path_prompt_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    title: &str,
    prompt_label: &str,
    initial_value: &str,
    ok_label: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let pal = DlgPalette::current();
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, title, 480, 154, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let text_keys = TextKeymap::from_connection(conn);
    let mut value = initial_value.to_string();
    let mut all_selected = false;
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let inp_r = (pad, pad + sp(26, scale), w - pad * 2, sp(26, scale));
        let cancel_lbl = i18n::tr("Cancel");
        let btn_w = [ok_label, cancel_lbl]
            .into_iter()
            .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular) + sp(22, scale))
            .max()
            .unwrap_or(0)
            .max(sp(86, scale))
            .min((w - pad * 3) / 2);
        let btn_h = sp(26, scale);
        let btn_y = h - sp(38, scale);
        let cancel_r = (w - pad - btn_w, btn_y, btn_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - btn_w, btn_y, btn_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            draw_text_top(&mut dlg.surf, text, prompt_label, pad, pad, w - pad, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_input_field_sel(&mut dlg.surf, text, &pal, inp_r, &value, true, all_selected, scale);
            dlg.surf.fill_rect(pad, btn_y - sp(12, scale), w - pad * 2, t1, pal.rule);
            draw_button(&mut dlg.surf, text, &pal, ok_r, ok_label, hover_id == 1, true, !value.trim().is_empty(), scale);
            draw_button(&mut dlg.surf, text, &pal, cancel_r, cancel_lbl, hover_id == 2, false, true, scale);
            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN {
                        let out = value.trim().to_string();
                        drop(dlg);
                        repaint_parent();
                        return if out.is_empty() { None } else { Some(out) };
                    } else if edit_field_key(&mut value, &mut all_selected, &text_keys, kp.detail, u16::from(kp.state), &[])
                        == FieldKey::Edited
                    {
                        need_draw = true;
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if hit_rect(mx, my, ok_r) && !value.trim().is_empty() {
                        let out = value.trim().to_string();
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 6. Restore icon layout > More... Modal (Restore / Rename / Delete + Preview)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_layouts_manager_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    cfg_dir: &Path,
    repaint_parent: &mut dyn FnMut(),
) -> Option<LayoutSnapshot> {
    let pal = DlgPalette::current();
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Icon layouts"),
        700,
        420,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut snaps = snapshots::list_snapshots(cfg_dir);
    let mut sel: usize = 0;
    let mut scroll: usize = 0;
    let mut hover_btn: u8 = 0; // 1=restore, 2=rename, 3=delete, 4=close
    let mut hover_row: Option<usize> = None;
    let mut need_draw = true;
    let mut mapped = false;
    let mut last_click: Option<(usize, std::time::Instant)> = None;

    loop {
        if !snaps.is_empty() && sel >= snaps.len() {
            sel = snaps.len() - 1;
        }
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let hdr_y = pad + sp(22, scale);
        let btn_h = sp(26, scale);
        let btn_y = h - pad - btn_h;
        let body_top = hdr_y + sp(4, scale);
        let body_h = (btn_y - pad - body_top).max(sp(120, scale));
        let preview_w = sp(210, scale);
        let list_w = (w - pad * 3 - preview_w).max(sp(240, scale));
        let list_r = (pad, body_top, list_w, body_h);
        let prev_r = (pad * 2 + list_w, body_top, preview_w, body_h);
        let col_hdr_h = sp(22, scale);
        let row_h = sp(24, scale);
        let visible_rows = ((list_r.3 - col_hdr_h) / row_h).max(1) as usize;

        let restore_lbl = i18n::tr("Restore");
        let rename_lbl = i18n::tr("Rename...");
        let delete_lbl = i18n::tr("Delete");
        let close_lbl = i18n::tr("Close");
        let btn_w = [restore_lbl, rename_lbl, delete_lbl, close_lbl]
            .into_iter()
            .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular) + sp(20, scale))
            .max()
            .unwrap_or(0)
            .max(sp(84, scale))
            .min((w - pad * 5) / 4);
        let gap = sp(8, scale);
        let restore_r = (pad, btn_y, btn_w, btn_h);
        let rename_r = (restore_r.0 + btn_w + gap, btn_y, btn_w, btn_h);
        let delete_r = (rename_r.0 + btn_w + gap, btn_y, btn_w, btn_h);
        let close_r = (w - pad - btn_w, btn_y, btn_w, btn_h);
        let has_sel = !snaps.is_empty();

        if need_draw {
            dlg.surf.clear(pal.dialog);
            let hint_el = text.elide_right(
                i18n::tr("Saved icon layouts. Named layouts are kept; automatic ones keep the newest 20."),
                w - pad * 2,
                11.0,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &hint_el,
                pad,
                pad,
                w - pad,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );

            // List box frame
            dlg.surf.fill_rect(list_r.0, list_r.1, list_r.2, list_r.3, pal.field);
            dlg.surf
                .stroke_rect(list_r.0, list_r.1, list_r.2, list_r.3, t1, pal.border);

            // List header
            dlg.surf
                .fill_rect(list_r.0 + t1, list_r.1 + t1, list_r.2 - t1 * 2, col_hdr_h, pal.tabrow);
            dlg.surf.fill_rect(
                list_r.0 + t1,
                list_r.1 + col_hdr_h,
                list_r.2 - t1 * 2,
                t1,
                pal.rule,
            );
            let col_date_x = list_r.0 + (list_r.2 * 48) / 100;
            let col_grid_x = list_r.0 + (list_r.2 * 76) / 100;
            let col_cnt_x = list_r.0 + (list_r.2 * 90) / 100;
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Name"),
                list_r.0 + sp(8, scale),
                list_r.1 + sp(4, scale),
                col_date_x - sp(4, scale),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Date"),
                col_date_x,
                list_r.1 + sp(4, scale),
                col_grid_x - sp(4, scale),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Grid"),
                col_grid_x,
                list_r.1 + sp(4, scale),
                col_cnt_x - sp(4, scale),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                "#",
                col_cnt_x,
                list_r.1 + sp(4, scale),
                list_r.0 + list_r.2 - sp(4, scale),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );

            if snaps.is_empty() {
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    i18n::tr("(No saved icon layouts yet)"),
                    list_r.0 + sp(12, scale),
                    list_r.1 + col_hdr_h + sp(12, scale),
                    list_r.0 + list_r.2 - sp(8, scale),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                let end = (scroll + visible_rows).min(snaps.len());
                for (vis_i, idx) in (scroll..end).enumerate() {
                    let ry = list_r.1 + col_hdr_h + t1 + (vis_i as i32) * row_h;
                    let is_sel = idx == sel;
                    let is_hov = hover_row == Some(idx);
                    if is_sel {
                        dlg.surf
                            .fill_rect(list_r.0 + t1, ry, list_r.2 - t1 * 2, row_h, pal.accent);
                    } else if is_hov {
                        dlg.surf
                            .fill_rect(list_r.0 + t1, ry, list_r.2 - t1 * 2, row_h, pal.btn_hov);
                    }
                    let sel_ink = theme::contrast_ink(pal.accent);
                    let fg = if is_sel { sel_ink } else { pal.text };
                    let fg_dim = if is_sel { sel_ink } else { pal.dim };
                    let snap = &snaps[idx];
                    let title_s = if snap.name.is_some() {
                        format!("★ {}", snapshots::title(snap))
                    } else {
                        snapshots::title(snap)
                    };
                    let date_s = snapshots::format_time_short(snap.time);
                    let grid_s = format!("{}x{}", snap.cols, snap.rows);
                    let cnt_s = snap.count.to_string();
                    let ty = ry + sp(4, scale);
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        &title_s,
                        list_r.0 + sp(8, scale),
                        ty,
                        col_date_x - sp(6, scale),
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        fg,
                    );
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        &date_s,
                        col_date_x,
                        ty,
                        col_grid_x - sp(4, scale),
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        fg_dim,
                    );
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        &grid_s,
                        col_grid_x,
                        ty,
                        col_cnt_x - sp(4, scale),
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        fg_dim,
                    );
                    draw_text_top(
                        &mut dlg.surf,
                        text,
                        &cnt_s,
                        col_cnt_x,
                        ty,
                        list_r.0 + list_r.2 - sp(6, scale),
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        fg_dim,
                    );
                }
            }

            // Right preview box (dots on screen grid shape)
            dlg.surf.fill_rect(prev_r.0, prev_r.1, prev_r.2, prev_r.3, pal.tabrow);
            dlg.surf
                .stroke_rect(prev_r.0, prev_r.1, prev_r.2, prev_r.3, t1, pal.border);
            if let Some(snap) = snaps.get(sel) {
                let cols = snap.cols.max(1) as f64;
                let rows = snap.rows.max(1) as f64;
                let aspect = cols / rows;
                let avail_w = (prev_r.2 - sp(20, scale)).max(20) as f64;
                let avail_h = (prev_r.3 - sp(44, scale)).max(20) as f64;
                let (bw, bh) = if avail_w / avail_h > aspect {
                    (avail_h * aspect, avail_h)
                } else {
                    (avail_w, avail_w / aspect)
                };
                let bx = prev_r.0 + ((prev_r.2 as f64 - bw) * 0.5).round() as i32;
                let by = prev_r.1 + sp(12, scale) + ((avail_h - bh) * 0.5).round() as i32;
                let bwi = bw.round().max(1.0) as i32;
                let bhi = bh.round().max(1.0) as i32;
                dlg.surf.fill_rect(bx, by, bwi, bhi, (30, 60, 110));
                dlg.surf.stroke_rect(bx, by, bwi, bhi, t1, pal.border);
                let dot = (((bw / cols).min(bh / rows) * 0.45).round() as i32).clamp(2, sp(6, scale));
                for &(gx, gy) in snap.pos.values() {
                    let dx = bx + (((gx + 0.5) * bw) / cols).round() as i32 - dot / 2;
                    let dy = by + (((gy + 0.5) * bh) / rows).round() as i32 - dot / 2;
                    dlg.surf.fill_rect(dx, dy, dot, dot, (255, 255, 255));
                }
                let cap = format!("{} {} ({}x{})", snap.count, i18n::tr("icons"), snap.cols, snap.rows);
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &cap,
                    prev_r.0 + sp(8, scale),
                    prev_r.1 + prev_r.3 - sp(22, scale),
                    prev_r.0 + prev_r.2 - sp(8, scale),
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }

            draw_button(
                &mut dlg.surf,
                text,
                &pal,
                restore_r,
                restore_lbl,
                hover_btn == 1,
                true,
                has_sel,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                &pal,
                rename_r,
                rename_lbl,
                hover_btn == 2,
                false,
                has_sel,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                &pal,
                delete_r,
                delete_lbl,
                hover_btn == 3,
                false,
                has_sel,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                &pal,
                close_r,
                close_lbl,
                hover_btn == 4,
                false,
                true,
                scale,
            );

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
            need_draw = false;
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) if ex.window == dlg.win => dlg.present(),
                Event::Expose(ex) if ex.window == parent => repaint_parent(),
                Event::ClientMessage(cm)
                    if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete =>
                {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN && has_sel {
                        let chosen = snaps[sel].clone();
                        drop(dlg);
                        repaint_parent();
                        return Some(chosen);
                    } else if ks == XK_UP && sel > 0 {
                        sel -= 1;
                        if sel < scroll {
                            scroll = sel;
                        }
                        need_draw = true;
                    } else if ks == XK_DOWN && sel + 1 < snaps.len() {
                        sel += 1;
                        if sel >= scroll + visible_rows {
                            scroll = sel + 1 - visible_rows;
                        }
                        need_draw = true;
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nb = if hit_rect(mx, my, restore_r) {
                        1
                    } else if hit_rect(mx, my, rename_r) {
                        2
                    } else if hit_rect(mx, my, delete_r) {
                        3
                    } else if hit_rect(mx, my, close_r) {
                        4
                    } else {
                        0
                    };
                    let nr = if mx >= list_r.0
                        && mx < list_r.0 + list_r.2
                        && my >= list_r.1 + col_hdr_h
                        && my < list_r.1 + list_r.3
                    {
                        let r_idx = scroll + ((my - (list_r.1 + col_hdr_h)) / row_h) as usize;
                        if r_idx < snaps.len() {
                            Some(r_idx)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if nb != hover_btn || nr != hover_row {
                        hover_btn = nb;
                        hover_row = nr;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win => {
                    if bp.detail == 4 && scroll > 0 {
                        scroll -= 1;
                        need_draw = true;
                    } else if bp.detail == 5 && scroll + visible_rows < snaps.len() {
                        scroll += 1;
                        need_draw = true;
                    } else if bp.detail == 1 {
                        let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                        if hit_rect(mx, my, close_r) {
                            drop(dlg);
                            repaint_parent();
                            return None;
                        } else if hit_rect(mx, my, restore_r) && has_sel {
                            let chosen = snaps[sel].clone();
                            drop(dlg);
                            repaint_parent();
                            return Some(chosen);
                        } else if hit_rect(mx, my, rename_r) && has_sel {
                            let cur_title = snapshots::title(&snaps[sel]);
                            let dlg_win = dlg.win;
                            let mut rep = || {
                                repaint_parent();
                                dlg.present();
                            };
                            if let Some(new_name) = show_path_prompt_dialog(
                                conn,
                                screen_num,
                                dlg_win,
                                text,
                                scale,
                                i18n::tr("Rename layout"),
                                i18n::tr("Layout name:"),
                                &cur_title,
                                i18n::tr("Rename"),
                                &mut rep,
                            ) {
                                let _ = snapshots::rename_snapshot(&mut snaps[sel], &new_name);
                                let keep_path = snaps[sel].path.clone();
                                snaps = snapshots::list_snapshots(cfg_dir);
                                sel = snaps
                                    .iter()
                                    .position(|s| s.path == keep_path)
                                    .unwrap_or(0);
                            }
                            need_draw = true;
                        } else if hit_rect(mx, my, delete_r) && has_sel {
                            let _ = snapshots::delete_snapshot(&snaps[sel]);
                            snaps = snapshots::list_snapshots(cfg_dir);
                            if !snaps.is_empty() && sel >= snaps.len() {
                                sel = snaps.len() - 1;
                            }
                            need_draw = true;
                        } else if mx >= list_r.0
                            && mx < list_r.0 + list_r.2
                            && my >= list_r.1 + col_hdr_h
                            && my < list_r.1 + list_r.3
                        {
                            let r_idx = scroll + ((my - (list_r.1 + col_hdr_h)) / row_h) as usize;
                            if r_idx < snaps.len() {
                                let is_dbl = last_click
                                    .map(|(pi, t)| pi == r_idx && t.elapsed() < Duration::from_millis(400))
                                    .unwrap_or(false);
                                sel = r_idx;
                                last_click = Some((r_idx, std::time::Instant::now()));
                                if is_dbl {
                                    let chosen = snaps[sel].clone();
                                    drop(dlg);
                                    repaint_parent();
                                    return Some(chosen);
                                }
                                need_draw = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Choice returned by [`show_exe_installer_dialog`] for `.exe` / `.msi` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExeInstallerChoice {
    SearchAppInstaller,
    OpenWith,
    Cancel,
}

fn wrap_dialog_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.split('\n') {
        if out.len() >= max_lines {
            break;
        }
        if para.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty() && text.measure_width(&cand, logical_px, scale, role) > max_w {
                out.push(cur);
                if out.len() >= max_lines {
                    cur = String::new();
                    break;
                }
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() && out.len() < max_lines {
            out.push(cur);
        }
    }
    out
}

/// Native helper dialog shown when the user opens a `.exe` or `.msi` installer file from Desktop.
#[allow(clippy::too_many_arguments)]
pub fn show_exe_installer_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    filename: &str,
    ext: &str,
    search_query: &str,
    repaint_parent: &mut dyn FnMut(),
) -> ExeInstallerChoice {
    if paths::in_automation() {
        return ExeInstallerChoice::Cancel;
    }
    let pal = DlgPalette::current();
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Executable file"),
        520,
        236,
        scale,
    ) else {
        return ExeInstallerChoice::Cancel;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_idx: Option<usize> = None;
    let mut focus_idx: usize = 0; // 0 = Search in App Installer, 1 = Open with..., 2 = Cancel
    let mut need_draw = true;
    let mut mapped = false;

    let ext_dot = if ext.is_empty() {
        ".exe".to_string()
    } else {
        format!(".{}", ext.to_ascii_lowercase())
    };
    let heading = format!("{filename} — {} ({ext_dot})", i18n::tr("Executable file"));
    let body = i18n::tr_dyn(
        "This file is a PC executable rather than a native Linux app.\n\n\
         Check App Installer for a native Linux version first, or run it via Steam Proton or WinBoat.",
    )
    .into_owned();
    let hint = if search_query.trim().is_empty() {
        None
    } else {
        Some(format!("{}: {}", i18n::tr("App Installer"), search_query.trim()))
    };

    let lbl_search = i18n::tr("Search in App Installer");
    let lbl_open_with = i18n::tr("Open with...");
    let lbl_cancel = i18n::tr("Cancel");

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(18, scale);
        let gap = sp(8, scale);
        let t1 = sp(1, scale).max(1);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let btn_pad_x = sp(22, scale);

        let w_cancel = (text.measure_width(lbl_cancel, 12.0, scale, FontRole::UiRegular) + btn_pad_x)
            .max(sp(82, scale));
        let w_open = (text.measure_width(lbl_open_with, 12.0, scale, FontRole::UiRegular) + btn_pad_x)
            .max(sp(102, scale));
        let w_search = (text.measure_width(lbl_search, 12.0, scale, FontRole::UiRegular) + btn_pad_x)
            .max(sp(168, scale));

        let r_cancel = (w - pad - w_cancel, btn_y, w_cancel, btn_h);
        let r_open = (r_cancel.0 - gap - w_open, btn_y, w_open, btn_h);
        let r_search = (r_open.0 - gap - w_search, btn_y, w_search, btn_h);
        let btns = [r_search, r_open, r_cancel];

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            let he = text.elide_right(&heading, w - pad * 2, 13.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &he, pad, y, w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            y += sp(28, scale);

            let lines = wrap_dialog_lines(text, &body, w - pad * 2, 11.5, scale, FontRole::UiRegular, 6);
            for line in lines {
                if line.is_empty() {
                    y += sp(8, scale);
                } else {
                    draw_text_top(&mut dlg.surf, text, &line, pad, y, w - pad, 11.5, scale, FontRole::UiRegular, pal.dim);
                    y += sp(19, scale);
                }
            }

            if let Some(ref hs) = hint {
                y += sp(4, scale);
                let he2 = text.elide_right(hs, w - pad * 2, 11.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &he2, pad, y, w - pad, 11.0, scale, FontRole::UiRegular, pal.note);
            }

            dlg.surf.fill_rect(pad, btn_y - sp(12, scale), w - pad * 2, t1, pal.rule);
            draw_button(&mut dlg.surf, text, &pal, r_search, lbl_search, hover_idx == Some(0), focus_idx == 0, true, scale);
            draw_button(&mut dlg.surf, text, &pal, r_open, lbl_open_with, hover_idx == Some(1), focus_idx == 1, true, scale);
            draw_button(&mut dlg.surf, text, &pal, r_cancel, lbl_cancel, hover_idx == Some(2), focus_idx == 2, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let choice_for = |idx: usize| match idx {
            0 => ExeInstallerChoice::SearchAppInstaller,
            1 => ExeInstallerChoice::OpenWith,
            _ => ExeInstallerChoice::Cancel,
        };

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else if e.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return ExeInstallerChoice::Cancel;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = btns.iter().position(|&r| hit_rect(mx, my, r));
                    if nh != hover_idx {
                        hover_idx = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some(idx) = btns.iter().position(|&r| hit_rect(mx, my, r)) {
                        drop(dlg);
                        repaint_parent();
                        return choice_for(idx);
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return ExeInstallerChoice::Cancel;
                    } else if ks == XK_RETURN {
                        drop(dlg);
                        repaint_parent();
                        return choice_for(focus_idx);
                    } else if ks == XK_TAB || ks == XK_RIGHT {
                        focus_idx = (focus_idx + 1) % 3;
                        need_draw = true;
                    } else if ks == XK_LEFT {
                        focus_idx = (focus_idx + 2) % 3;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `us,ua` keymap rows starting at keycode 38: a/A/Cyrillic_ef, g/G/Cyrillic_ghe,
    // slash (keycode 40), BackSpace (keycode 41).
    fn field_keymap() -> TextKeymap {
        TextKeymap::from_table(
            38,
            4,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, //
                0x67, 0x47, 0x06c7, 0x06e7, //
                0x2f, 0x3f, 0x2e, 0x2c, //
                XK_BACKSPACE, XK_BACKSPACE, 0, 0,
            ],
        )
    }

    #[test]
    fn field_ctrl_a_selects_all_instead_of_typing_a() {
        let km = field_keymap();
        let mut buf = String::from("big.bin");
        let mut all = false;
        assert_eq!(edit_field_key(&mut buf, &mut all, &km, 38, 1 << 2, &[]), FieldKey::Edited);
        assert!(all);
        assert_eq!(buf, "big.bin", "Ctrl+A must not insert a letter");
        // The next typed key replaces the whole selection.
        assert_eq!(edit_field_key(&mut buf, &mut all, &km, 39, 0, &[]), FieldKey::Edited);
        assert_eq!(buf, "g");
        assert!(!all);
        // Other Ctrl combos are ignored, never typed.
        assert_eq!(edit_field_key(&mut buf, &mut all, &km, 39, 1 << 2, &[]), FieldKey::Ignored);
        assert_eq!(buf, "g");
        // Ctrl+A then Backspace clears.
        edit_field_key(&mut buf, &mut all, &km, 38, 1 << 2, &[]);
        edit_field_key(&mut buf, &mut all, &km, 41, 0, &[]);
        assert_eq!(buf, "");
    }

    #[test]
    fn field_types_active_layout_and_honours_forbidden_chars() {
        let km = field_keymap();
        let mut buf = String::new();
        let mut all = false;
        for (kc, st) in [(39, 1 << 13), (38, 1 << 13), (39, 0)] {
            edit_field_key(&mut buf, &mut all, &km, kc, st, &['/']);
        }
        assert_eq!(buf, "гфg");
        assert_eq!(edit_field_key(&mut buf, &mut all, &km, 40, 0, &['/']), FieldKey::Ignored);
        assert_eq!(buf, "гфg");
        // Ctrl+A also works while the Ukrainian layout is active.
        assert_eq!(edit_field_key(&mut buf, &mut all, &km, 38, (1 << 13) | (1 << 2), &[]), FieldKey::Edited);
        assert!(all);
        edit_field_key(&mut buf, &mut all, &km, 41, 0, &[]);
        assert_eq!(buf, "");
        // Ctrl+A on an empty field selects nothing.
        edit_field_key(&mut buf, &mut all, &km, 38, 1 << 2, &[]);
        assert!(!all);
    }

    #[test]
    fn test_recycle_bin_policy_roundtrip_preserves_sibling_keys() {
        let dir = PathBuf::from(format!("/tmp/nfua-desktop-test-rbpol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");

        // Seed sibling explorer config keys
        let mut seed = Map::new();
        seed.insert("folder_icons".into(), json!("clean"));
        seed.insert("show_hidden".into(), json!(true));
        config::atomic_write_json(&cfg, &seed).unwrap();

        // Defaults when trash keys absent
        let def = load_recycle_bin_policy(&cfg);
        assert_eq!(
            def,
            RecycleBinPolicy {
                max_mb: DEFAULT_TRASH_MB,
                immediate: false,
                confirm_trash: true,
            }
        );

        // Save updated policy
        let want = RecycleBinPolicy {
            max_mb: 8192,
            immediate: true,
            confirm_trash: false,
        };
        save_recycle_bin_policy(&cfg, &want).unwrap();
        assert_eq!(load_recycle_bin_policy(&cfg), want);

        // Sibling keys must remain intact!
        let after = config::read(&cfg);
        assert_eq!(after.get("folder_icons"), Some(&json!("clean")));
        assert_eq!(after.get("show_hidden"), Some(&json!(true)));

        let _ = fs::remove_dir_all(&dir);
    }
}
