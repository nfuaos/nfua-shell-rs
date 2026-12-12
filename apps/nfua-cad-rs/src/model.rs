//! Pure Ctrl+Alt+Del page model: exact 1:1 geometry, focus, scrolling, keyboard & mouse
//! interaction matching `nfua_cad/model.py`.

use std::collections::HashSet;
use std::ops::Range;

use nfua_common_rs::i18n;
use nfua_common_rs::protected::Protection;

use crate::hang::Row;

// X11 keysyms (group 0)
pub const XK_UP: u32 = 0xff52;
pub const XK_DOWN: u32 = 0xff54;
pub const XK_LEFT: u32 = 0xff51;
pub const XK_RIGHT: u32 = 0xff53;
pub const XK_TAB: u32 = 0xff09;
pub const XK_ISO_LEFT_TAB: u32 = 0xfe20;
pub const XK_RETURN: u32 = 0xff0d;
pub const XK_KP_ENTER: u32 = 0xff8d;
pub const XK_SPACE: u32 = 0x0020;
pub const XK_ESCAPE: u32 = 0xff1b;
pub const XK_SHIFT_L: u32 = 0xffe1;
pub const XK_SHIFT_R: u32 = 0xffe2;
pub const XK_CONTROL_L: u32 = 0xffe3;
pub const XK_CONTROL_R: u32 = 0xffe4;
pub const XK_ALT_L: u32 = 0xffe9;
pub const XK_ALT_R: u32 = 0xffea;
pub const XK_META_L: u32 = 0xffe7;
pub const XK_META_R: u32 = 0xffe8;
pub const XK_SUPER_L: u32 = 0xffeb;
pub const XK_SUPER_R: u32 = 0xffec;
pub const XK_DELETE: u32 = 0xffff;
pub const XK_KP_DELETE: u32 = 0xff9f;
pub const XK_KP_DECIMAL: u32 = 0xffae;

fn is_modifier(ks: u32) -> bool {
    matches!(
        ks,
        XK_SHIFT_L
            | XK_SHIFT_R
            | XK_CONTROL_L
            | XK_CONTROL_R
            | XK_ALT_L
            | XK_ALT_R
            | XK_META_L
            | XK_META_R
            | XK_SUPER_L
            | XK_SUPER_R
    )
}

fn kp_digit(ks: u32) -> Option<usize> {
    if (0xffb1..=0xffb9).contains(&ks) {
        Some((ks - 0xffb0) as usize)
    } else {
        None
    }
}

pub const MAIN_LINKS: &[(&str, &str, Option<char>)] = &[
    ("lock", "Lock", Some('l')),
    ("switch", "Switch user", Some('s')),
    ("signout", "Sign out", Some('o')),
    ("password", "Change a password", Some('p')),
    ("taskmgr", "Task Manager", Some('t')),
];

pub const TROUBLE_LINKS: &[(&str, &str, Option<char>)] = &[
    ("ts:taskbar", "Restart the taskbar", Some('b')),
    ("ts:desktop", "Restart the desktop", Some('d')),
    ("ts:explorer", "Restart File Explorer", Some('x')),
    ("ts:wm", "Restart the window manager", Some('w')),
    ("ts:display", "Fix the display", Some('y')),
    ("pick", "Pick a window to end", Some('k')),
    ("back", "Back", None),
];

pub const POWER_ROWS: &[(&str, &str, Option<char>)] = &[
    ("power:shutdown", "Shut down", Some('u')),
    ("power:restart", "Restart", Some('r')),
    ("power:dialog", "Shut down or sign out\u{2026}", Some('d')),
];

pub const MAX_ROWS: usize = 5;

/// Main page: the five actions as one row of square tiles (logical px).
pub const TILE_W: i32 = 128;
pub const TILE_H: i32 = 112;
pub const TILE_GAP: i32 = 12;
/// Troubleshoot page: one tile per row in a centred column (logical px).
pub const LIST_W: i32 = 440;
pub const LIST_H: i32 = 40;
pub const LIST_STRIDE: i32 = 46;
/// Header with the 3x3 emblem and the screen title (logical px from the monitor top).
pub const HEADER_TOP: i32 = 18;
pub const HEADER_H: i32 = 44;

#[derive(Debug, Clone)]
pub struct Item {
    pub id: String,
    pub kind: &'static str, // "link" | "button" | "corner" | "icon" | "menu"
    pub rect: (i32, i32, i32, i32),
    pub label: String,
    pub accel: Option<char>,
    pub enabled: bool,
    pub row: Option<usize>,
}

impl Item {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let (rx, ry, rw, rh) = self.rect;
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }
}

/// One open confirmation at a time: the size difference between the variants does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ConfirmKind {
    Process {
        row: Row,
        has_group: bool,
        no_end: bool,
    },
    Action {
        button_id: &'static str,
        button_label: &'static str,
    },
}

#[derive(Debug, Clone)]
pub struct ConfirmState {
    pub kind: ConfirmKind,
    pub title: String,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Model {
    pub w: i32,
    pub h: i32,
    pub s: f32,
    pub mon: (i32, i32, i32, i32),
    pub page: &'static str, // "main" | "troubleshoot" | "confirm" | "pick"
    pub power_open: bool,
    pub top: usize,
    pub rows: Vec<Row>,
    pub checking: bool,
    pub raw_kbd: bool,
    pub raw_ptr: bool,
    pub settling: bool,
    pub status: String,
    pub confirm: Option<ConfirmState>,
    pub focus: String,
    pub focus_visible: bool,
    pub auto: bool,
    pub checking_n: usize,
    pub hover: Option<String>,
    pub pressed: Option<String>,
    pub mods: HashSet<u32>,
    pub footer: bool,
    /// "Switch user" can work (display manager probe said yes). Disabled until then.
    pub switch_ok: bool,
}

impl Model {
    pub fn new(width: i32, height: i32, scale: f32, mon: Option<(i32, i32, i32, i32)>) -> Self {
        let mut m = Self {
            w: width,
            h: height,
            s: scale,
            mon: mon.unwrap_or((0, 0, width, height)),
            page: "main",
            power_open: false,
            top: 0,
            rows: Vec::new(),
            checking: true,
            raw_kbd: false,
            raw_ptr: false,
            settling: true,
            status: String::new(),
            confirm: None,
            focus: "lock".into(),
            focus_visible: false,
            auto: true,
            checking_n: 0,
            hover: None,
            pressed: None,
            mods: HashSet::new(),
            footer: true,
            switch_ok: false,
        };
        m.reset();
        m
    }

    pub fn reset(&mut self) {
        self.page = "main";
        self.power_open = false;
        self.top = 0;
        self.rows.clear();
        self.checking = true;
        self.raw_kbd = false;
        self.raw_ptr = false;
        self.settling = true;
        self.status.clear();
        self.confirm = None;
        self.focus = "lock".into();
        self.focus_visible = false;
        self.auto = true;
        self.checking_n = 0;
        self.hover = None;
        self.pressed = None;
        self.mods.clear();
    }

    pub fn px(&self, v: i32) -> i32 {
        ((v as f32) * self.s).round() as i32
    }

    pub fn pxf(&self, v: f32) -> i32 {
        (v * self.s).round() as i32
    }

    pub fn raw(&self) -> bool {
        self.raw_kbd || self.raw_ptr
    }

    fn col(&self) -> (i32, i32) {
        let (mx, _my, mw, _mh) = self.mon;
        let w = self.px(LIST_W);
        (mx + (mw - w) / 2, w)
    }

    /// Left edge of the main page's tile row.
    fn tile_row_x(&self) -> i32 {
        let (mx, _my, mw, _mh) = self.mon;
        let n = MAIN_LINKS.len() as i32;
        let total = n * self.px(TILE_W) + (n - 1) * self.px(TILE_GAP);
        mx + (mw - total) / 2
    }

    /// Header strip (emblem + title), shown on every page but pick mode.
    pub fn header_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if self.page == "pick" {
            return None;
        }
        let (mx, my, mw, _mh) = self.mon;
        Some((mx, my + self.px(HEADER_TOP), mw, self.px(HEADER_H)))
    }

    fn panel_h(&self, n: usize) -> i32 {
        self.px(52) + (n as i32) * self.px(56) + self.px(12)
    }

    fn below_links(&self, page: &str) -> i32 {
        let raw = self.raw() && matches!(page, "main" | "troubleshoot");
        let mut h = if raw {
            self.px(28) + self.px(56)
        } else {
            0
        };
        if !self.status.is_empty() {
            h += self.px(if raw { 8 } else { 28 }) + self.px(28);
        }
        h
    }

    /// `(rows_on_screen, top_of_links, cancel_y)` — exact 1:1 port of `Model._geometry()`.
    fn geometry(&self, page: &str) -> (usize, i32, i32) {
        let (_mx, my, _mw, mh) = self.mon;
        let block = if page == "main" {
            self.px(TILE_H) + self.px(6)
        } else {
            TROUBLE_LINKS.len() as i32 * self.px(LIST_STRIDE)
        };
        let below = self.below_links(page);
        let shift = if page == "troubleshoot" {
            self.px(30)
        } else {
            0
        };
        let want = if page == "main" {
            self.rows.len().min(MAX_ROWS)
        } else {
            0
        };
        let centre = my + (mh - block) / 2;

        let links_top = |n: usize, gap: i32| -> i32 {
            let mut top = centre;
            if n > 0 {
                top = top.max(my + self.px(70) + self.panel_h(n) + gap);
            }
            top + shift
        };
        let end = |top: i32| -> i32 { top + block - self.px(6) + below };

        let top = links_top(want, self.px(48));
        let cancel_y = (top + block + self.px(150))
            .max(my + ((mh as f64) * 0.80) as i32)
            .min(my + mh - self.px(120));
        if end(top) + self.px(16) <= cancel_y {
            return (want, top, cancel_y);
        }
        let short_cancel_y = my + mh - self.px(84);
        let room = short_cancel_y - self.px(16);
        if want > 0 {
            let mut n = want;
            while n > 1 && end(links_top(n, self.px(24))) > room {
                n -= 1;
            }
            return (n, links_top(n, self.px(24)), short_cancel_y);
        }
        let short_top = (my + self.px(70) + shift)
            .max(links_top(0, 0).min(room - (block - self.px(6) + below)));
        (0, short_top, short_cancel_y)
    }

    pub fn rows_fit(&self) -> usize {
        if self.rows.is_empty() {
            MAX_ROWS
        } else {
            self.geometry("main").0.max(1)
        }
    }

    pub fn panel_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if self.rows.is_empty() || self.page != "main" {
            return None;
        }
        let (mx, my, mw, _mh) = self.mon;
        let w = if i18n::current_locale() == "en" {
            self.px(820)
        } else {
            self.px(920).min(mw - self.px(40))
        };
        let n = self.rows.len().min(self.rows_fit());
        Some((mx + (mw - w) / 2, my + self.px(70), w, self.panel_h(n)))
    }

    pub fn visible(&self) -> Range<usize> {
        let stop = self.rows.len().min(self.top + self.rows_fit());
        self.top.min(stop)..stop
    }

    pub fn layout(&self) -> Vec<Item> {
        let mut items = Vec::new();
        let (mx, my, mw, mh) = self.mon;
        if self.page == "pick" {
            return items;
        }
        if self.page == "confirm" {
            if let Some(ref c) = self.confirm {
                let bh = self.px(36);
                let gap = self.px(12);
                let mut ids: Vec<(&str, &str, bool)> = Vec::new();
                match &c.kind {
                    ConfirmKind::Process {
                        has_group, no_end, ..
                    } => {
                        ids.push(("confirm:end", "End task", !*no_end));
                        ids.push(("confirm:force", "Force kill", true));
                        if *has_group {
                            ids.push(("confirm:game", "Kill game", true));
                        }
                    }
                    ConfirmKind::Action {
                        button_id,
                        button_label,
                    } => {
                        ids.push((button_id, button_label, true));
                    }
                }
                ids.push(("confirm:cancel", "Cancel", true));
                let bw = if i18n::current_locale() == "en" {
                    self.px(140)
                } else {
                    self.px(184)
                        .min(((mw - self.px(48)) / (ids.len() as i32)) - gap)
                };
                let total = (ids.len() as i32) * bw + ((ids.len() as i32) - 1) * gap;
                let x = mx + (mw - total) / 2;
                let y = my + mh / 2 + self.px(40);
                for (i, (iid, label, enabled)) in ids.into_iter().enumerate() {
                    items.push(Item {
                        id: iid.to_string(),
                        kind: "button",
                        rect: (x + (i as i32) * (bw + gap), y, bw, bh),
                        label: i18n::tr(label).to_string(),
                        accel: None,
                        enabled,
                        row: None,
                    });
                }
            }
            return items;
        }

        if let Some((x0, y0, w0, _h0)) = self.panel_rect() {
            for i in self.visible() {
                let r = &self.rows[i];
                let ry = y0 + self.px(52) + ((i - self.top) as i32) * self.px(56);
                let bh = self.px(32);
                let bw = if i18n::current_locale() == "en" {
                    self.px(104)
                } else {
                    self.px(148)
                };
                let gap = self.px(8);
                let mut bx = x0 + w0 - self.px(16);
                let enabled = r.protection != Protection::Critical && r.state != "gone";
                let mut row_items: Vec<Item> = Vec::new();
                // Right-to-left placement, then reversed to left-to-right focus order
                if !r.group.is_empty() {
                    bx -= bw;
                    row_items.push(Item {
                        id: format!("game:{i}"),
                        kind: "button",
                        rect: (bx, ry + self.px(10), bw, bh),
                        label: i18n::tr("Kill game").into(),
                        accel: None,
                        enabled,
                        row: Some(i),
                    });
                    bx -= gap;
                }
                bx -= bw;
                row_items.push(Item {
                    id: format!("force:{i}"),
                    kind: "button",
                    rect: (bx, ry + self.px(10), bw, bh),
                    label: i18n::tr("Force kill").into(),
                    accel: None,
                    enabled,
                    row: Some(i),
                });
                bx -= gap;
                bx -= bw;
                row_items.push(Item {
                    id: format!("end:{i}"),
                    kind: "button",
                    rect: (bx, ry + self.px(10), bw, bh),
                    label: i18n::tr("End task").into(),
                    accel: None,
                    enabled,
                    row: Some(i),
                });
                row_items.reverse();
                items.extend(row_items);
            }
        }

        let links = if self.page == "main" {
            MAIN_LINKS
        } else {
            TROUBLE_LINKS
        };
        let (cx, cw) = self.col();
        let (_n, top, cancel_y) = self.geometry(if self.page == "main" {
            "main"
        } else {
            "troubleshoot"
        });
        let tx = self.tile_row_x();
        for (i, &(iid, label, acc)) in links.iter().enumerate() {
            let rect = if self.page == "main" {
                let x = tx + (i as i32) * (self.px(TILE_W) + self.px(TILE_GAP));
                (x, top, self.px(TILE_W), self.px(TILE_H))
            } else {
                (cx, top + (i as i32) * self.px(LIST_STRIDE), cw, self.px(LIST_H))
            };
            items.push(Item {
                id: iid.to_string(),
                kind: "link",
                rect,
                label: i18n::tr(label).to_string(),
                accel: acc,
                enabled: iid != "switch" || self.switch_ok,
                row: None,
            });
        }

        if self.page == "main" {
            let corner_w = if i18n::current_locale() == "en" {
                self.px(200)
            } else {
                self.px(270)
            };
            items.push(Item {
                id: "troubleshoot".into(),
                kind: "corner",
                rect: (
                    mx + self.px(24),
                    my + mh - self.px(64),
                    corner_w,
                    self.px(40),
                ),
                label: format!("{} \u{25b8}", i18n::tr("Troubleshoot")),
                accel: Some('r'),
                enabled: true,
                row: None,
            });
        }

        let cancel_w = if i18n::current_locale() == "en" {
            self.px(160)
        } else {
            self.px(190)
        };
        items.push(Item {
            id: "cancel".into(),
            kind: "button",
            rect: (
                mx + (mw - cancel_w) / 2,
                cancel_y,
                cancel_w,
                self.px(36),
            ),
            label: i18n::tr("Cancel").into(),
            accel: None,
            enabled: true,
            row: None,
        });

        if self.page == "main" {
            items.push(Item {
                id: "power".into(),
                kind: "icon",
                rect: (
                    mx + mw - self.px(72),
                    my + mh - self.px(72),
                    self.px(48),
                    self.px(48),
                ),
                label: i18n::tr("Power").into(),
                accel: Some('u'),
                enabled: true,
                row: None,
            });
            if self.power_open {
                let pw = if i18n::current_locale() == "en" {
                    self.px(260)
                } else {
                    self.px(320).min(mw - self.px(48))
                };
                let ph = self.px(40);
                let px_ = mx + mw - self.px(24) - pw;
                let py = my + mh - self.px(80) - (POWER_ROWS.len() as i32) * ph - self.px(8);
                for (i, &(iid, label, acc)) in POWER_ROWS.iter().enumerate() {
                    items.push(Item {
                        id: iid.to_string(),
                        kind: "menu",
                        rect: (px_, py + self.px(4) + (i as i32) * ph, pw, ph),
                        label: i18n::tr(label).to_string(),
                        accel: acc,
                        enabled: true,
                        row: None,
                    });
                }
            }
        }
        items
    }

    pub fn power_menu_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let rows: Vec<Item> = self
            .layout()
            .into_iter()
            .filter(|it| it.kind == "menu")
            .collect();
        let first = rows.first()?;
        let (x, y, w, h) = first.rect;
        Some((
            x,
            y - self.px(4),
            w,
            (rows.len() as i32) * h + self.px(8),
        ))
    }

    pub fn warning_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if !self.raw() || !matches!(self.page, "main" | "troubleshoot") {
            return None;
        }
        let items = self.layout();
        let last_link = items.iter().rev().find(|it| it.kind == "link")?;
        let (_x, y, _w, h) = last_link.rect;
        let (mx, _my, mw, _mh) = self.mon;
        let ww = if i18n::current_locale() == "en" {
            self.px(760)
        } else {
            self.px(860).min(mw - self.px(40))
        };
        Some((mx + (mw - ww) / 2, y + h + self.px(28), ww, self.px(56)))
    }

    pub fn status_rect(&self) -> (i32, i32, i32, i32) {
        let wr = self.warning_rect();
        let items = self.layout();
        let last_link = items.iter().rev().find(|it| it.kind == "link");
        let (mx, my, mw, mh) = self.mon;
        let y = if let Some((_, wy, _, wh)) = wr {
            wy + wh + self.px(8)
        } else if let Some(ll) = last_link {
            ll.rect.1 + ll.rect.3 + self.px(28)
        } else {
            my + mh / 2 + self.px(100)
        };
        (mx + self.px(40), y, mw - self.px(80), self.px(28))
    }

    // -----------------------------------------------------------------------
    // Focus & scrolling
    // -----------------------------------------------------------------------

    pub fn focusable(&self) -> Vec<Item> {
        let items: Vec<Item> = self.layout().into_iter().filter(|it| it.enabled).collect();
        if self.power_open {
            items.into_iter().filter(|it| it.kind == "menu").collect()
        } else {
            items
        }
    }

    pub fn find(&self, iid: &str) -> Option<Item> {
        self.layout().into_iter().find(|it| it.id == iid)
    }

    pub fn move_focus(&mut self, step: i32) {
        let items = self.focusable();
        if items.is_empty() {
            return;
        }
        self.auto = false;
        if self.power_open {
            // The open power menu shows ONE highlight: the keyboard takes it over from
            // the mouse, so a stale hover row never stays lit next to the focused row.
            self.hover = None;
        }
        let pos = items.iter().position(|it| it.id == self.focus);
        if !self.focus_visible && pos.is_some() {
            self.focus_visible = true;
            return;
        }
        let len = items.len() as i32;
        let idx = match pos {
            Some(i) => i as i32,
            None => {
                if step > 0 {
                    -1
                } else {
                    0
                }
            }
        };
        let next_idx = (idx + step).rem_euclid(len) as usize;

        if let Some(cur_i) = pos {
            let cur = &items[cur_i];
            if let Some(cur_row) = cur.row {
                if self.page == "main" {
                    let same_row: Vec<&str> = items
                        .iter()
                        .filter(|it| it.row == Some(cur_row))
                        .map(|it| it.id.as_str())
                        .collect();
                    let edge = if step > 0 {
                        same_row.last().copied()
                    } else {
                        same_row.first().copied()
                    };
                    let nr_i = cur_row as i32 + if step > 0 { 1 } else { -1 };
                    if edge == Some(cur.id.as_str())
                        && nr_i >= 0
                        && (nr_i as usize) < self.rows.len()
                    {
                        let nr = nr_i as usize;
                        let vis = self.visible();
                        if !vis.contains(&nr) {
                            self.show_row(nr);
                            let row_ids: Vec<String> = self
                                .focusable()
                                .into_iter()
                                .filter(|it| it.row == Some(nr))
                                .map(|it| it.id)
                                .collect();
                            if !row_ids.is_empty() {
                                self.focus = if step > 0 {
                                    row_ids[0].clone()
                                } else {
                                    row_ids[row_ids.len() - 1].clone()
                                };
                                self.focus_visible = true;
                                return;
                            }
                        }
                    }
                }
            }
        }

        self.focus = items[next_idx].id.clone();
        self.focus_visible = true;
    }

    /// Switch to the confirm page for `cf`, defaulting focus to `confirm:cancel` (safe `No`
    /// default so accidental Enter/Space never confirms a destructive action). Clears any status
    /// line left by an earlier action.
    pub fn open_confirm(&mut self, cf: ConfirmState, _primary: &str) {
        self.confirm = Some(cf);
        self.page = "confirm";
        self.power_open = false;
        self.hover = None;
        self.status.clear();
        self.focus_to("confirm:cancel", true);
    }

    pub fn focus_to(&mut self, iid: &str, visible: bool) {
        self.focus = iid.to_string();
        self.focus_visible = visible;
        self.auto = false;
    }

    pub fn default_focus(&mut self) {
        self.apply_default_focus();
        self.auto = true;
    }

    fn apply_default_focus(&mut self) {
        let c = self.culprit();
        if self.page == "main" && self.raw() {
            if let Some(ci) = c {
                if self.top == 0 && ci >= self.rows_fit() {
                    self.show_row(ci);
                }
                let fid = format!("force:{ci}");
                if self.find(&fid).is_some_and(|it| it.enabled) {
                    self.focus = fid;
                    self.focus_visible = true;
                    return;
                }
            }
        }
        match self.page {
            "main" => {
                self.focus = "lock".into();
                self.focus_visible = false;
            }
            "troubleshoot" => {
                self.focus = "ts:taskbar".into();
            }
            "confirm" => {
                self.focus = "confirm:cancel".into();
                self.focus_visible = true;
            }
            _ => {}
        }
    }

    pub fn scroll(&mut self, step: i32) -> bool {
        let fit = self.rows_fit();
        let max_top = self.rows.len().saturating_sub(fit) as i32;
        let next_top = (self.top as i32 + step).clamp(0, max_top) as usize;
        let moved = next_top != self.top;
        self.top = next_top;
        if moved {
            if let Some((verb, idx_s)) = self.focus.split_once(':') {
                if matches!(verb, "end" | "force" | "game") {
                    if let Ok(i) = idx_s.parse::<usize>() {
                        let clamped = i.clamp(self.top, self.top + fit.saturating_sub(1));
                        let mut v = verb;
                        if self.find(&format!("{v}:{clamped}")).is_none() {
                            v = "force";
                        }
                        self.focus = format!("{v}:{clamped}");
                    }
                }
            }
        }
        moved
    }

    pub fn show_row(&mut self, i: usize) {
        let fit = self.rows_fit();
        if i < self.top {
            self.top = i;
        } else if i >= self.top + fit {
            self.top = i.saturating_add(1).saturating_sub(fit);
        }
        let max_top = self.rows.len().saturating_sub(fit);
        self.top = self.top.min(max_top);
    }

    pub fn culprit(&self) -> Option<usize> {
        self.rows
            .iter()
            .take(MAX_ROWS)
            .position(|r| r.culprit)
    }

    pub fn set_rows(&mut self, rows: Vec<Row>) {
        let old = self.focus.split_once(':').and_then(|(verb, idx_s)| {
            if matches!(verb, "end" | "force" | "game") {
                let idx = idx_s.parse::<usize>().ok()?;
                let r = self.rows.get(idx)?;
                Some((verb.to_string(), r.key()))
            } else {
                None
            }
        });
        let top_key = self.rows.get(self.top).map(|r| r.key());
        self.rows = rows;
        self.checking = false;
        if let Some(tk) = top_key {
            if let Some(pos) = self.rows.iter().position(|r| r.key() == tk) {
                self.top = pos;
            }
        }
        let clamp_target = self.top.min(self.rows.len().saturating_sub(1));
        self.show_row(clamp_target);

        if let Some((verb, old_key)) = old {
            if let Some(pos) = self.rows.iter().position(|r| r.key() == old_key) {
                self.show_row(pos);
                let cand = format!("{verb}:{pos}");
                if self.find(&cand).is_some() {
                    self.focus = cand;
                    return;
                }
            }
        }
        if self.auto {
            self.default_focus();
        } else if self.find(&self.focus).is_none() {
            let fv = self.focus_visible;
            self.focus_to("lock", fv);
        }
    }

    // -----------------------------------------------------------------------
    // Input handling
    // -----------------------------------------------------------------------

    pub fn key(&mut self, keysym: u32, down: bool) -> Option<String> {
        if is_modifier(keysym) {
            if down {
                self.mods.insert(keysym);
            } else {
                self.mods.remove(&keysym);
            }
            return None;
        }
        if !down {
            return None;
        }
        let has_ctrl = self.mods.contains(&XK_CONTROL_L) || self.mods.contains(&XK_CONTROL_R);
        let has_alt_super = self.mods.contains(&XK_ALT_L)
            || self.mods.contains(&XK_ALT_R)
            || self.mods.contains(&XK_SUPER_L)
            || self.mods.contains(&XK_SUPER_R);
        if matches!(keysym, XK_DELETE | XK_KP_DELETE | XK_KP_DECIMAL) && has_ctrl {
            return None; // Ctrl+Alt+Del repeat
        }
        if has_ctrl || has_alt_super {
            return None;
        }
        let shift = self.mods.contains(&XK_SHIFT_L) || self.mods.contains(&XK_SHIFT_R);
        if keysym == XK_ESCAPE {
            return self.escape();
        }
        if matches!(keysym, XK_DOWN | XK_RIGHT) || (keysym == XK_TAB && !shift) {
            self.move_focus(1);
            return None;
        }
        if matches!(keysym, XK_UP | XK_LEFT | XK_ISO_LEFT_TAB) || (keysym == XK_TAB && shift) {
            self.move_focus(-1);
            return None;
        }
        if matches!(keysym, XK_RETURN | XK_KP_ENTER | XK_SPACE) {
            if !self.focus_visible {
                self.focus_visible = true;
                self.auto = false;
                return None;
            }
            let it = self.find(&self.focus);
            return self.activate(it);
        }
        let digit = if (0x31..=0x39).contains(&keysym) {
            Some((keysym - 0x30) as usize)
        } else {
            kp_digit(keysym)
        };
        if let Some(d) = digit {
            if self.page == "main" && self.top + d <= self.rows.len() && d <= self.rows_fit() {
                let fid = format!("force:{}", self.top + d - 1);
                if self.find(&fid).is_some_and(|it| it.enabled) {
                    self.focus_to(&fid, true);
                }
                return None;
            }
        }
        if (0x61..=0x7a).contains(&keysym) || (0x41..=0x5a).contains(&keysym) {
            if let Some(ch) = char::from_u32(keysym) {
                return self.accel(ch.to_ascii_lowercase());
            }
        }
        None
    }

    pub fn accel(&mut self, ch: char) -> Option<String> {
        if self.page == "main"
            && !self.power_open
            && matches!(ch, 'e' | 'f' | 'g')
            && !self.rows.is_empty()
        {
            let i = self.row_of_focus()?;
            let verb = match ch {
                'e' => "end",
                'f' => "force",
                'g' => "game",
                _ => return None,
            };
            let it = self.find(&format!("{verb}:{i}"));
            return self.activate(it);
        }
        if matches!(self.page, "main" | "troubleshoot") && ch == 'k' {
            return Some("pick".to_string());
        }
        let target = self
            .focusable()
            .into_iter()
            .find(|it| it.accel == Some(ch));
        self.activate(target)
    }

    /// Row the one-key E / F / G accelerators act on (badged in the panel).
    pub fn row_of_focus(&self) -> Option<usize> {
        if let Some(it) = self.find(&self.focus) {
            if it.row.is_some() {
                return it.row;
            }
        }
        if let Some(c) = self.culprit() {
            return Some(c);
        }
        if self.rows.len() == 1 {
            Some(0)
        } else {
            None
        }
    }

    pub fn escape(&mut self) -> Option<String> {
        if self.power_open {
            self.power_open = false;
            self.focus_to("power", true);
            return None;
        }
        if self.page == "troubleshoot" {
            return Some("back".to_string());
        }
        if self.page == "confirm" {
            return Some("confirm:cancel".to_string());
        }
        if self.page == "pick" {
            return Some("pick:cancel".to_string());
        }
        Some("cancel".to_string())
    }

    pub fn activate(&mut self, it: Option<Item>) -> Option<String> {
        let it = it?;
        if !it.enabled {
            return None;
        }
        self.focus = it.id.clone();
        self.hover = None;
        self.auto = false;
        Some(it.id)
    }

    pub fn item_at(&self, x: i32, y: i32) -> Option<Item> {
        let items = self.layout();
        if self.power_open {
            return items
                .into_iter()
                .find(|it| it.kind == "menu" && it.contains(x, y));
        }
        items.into_iter().find(|it| it.contains(x, y))
    }

    pub fn press(&mut self, x: i32, y: i32) {
        let it = self.item_at(x, y);
        self.pressed = it.as_ref().filter(|i| i.enabled).map(|i| i.id.clone());
        if self.power_open && it.is_none() {
            self.power_open = false;
        }
    }

    pub fn release(&mut self, x: i32, y: i32) -> Option<String> {
        let it = self.item_at(x, y);
        let was = self.pressed.take();
        if let Some(item) = it {
            if Some(item.id.as_str()) == was.as_deref() {
                self.focus_visible = false;
                return self.activate(Some(item));
            }
        }
        None
    }

    pub fn motion(&mut self, x: i32, y: i32) -> bool {
        let new = self
            .item_at(x, y)
            .filter(|it| it.enabled)
            .map(|it| it.id);
        let mut changed = new != self.hover;
        if self.power_open {
            if let Some(id) = new.as_deref() {
                // Hovering a power-menu row moves the menu focus there (single highlight,
                // Enter activates what the user sees lit).
                if self.focus != id {
                    let vis = self.focus_visible;
                    self.focus_to(id, vis);
                    changed = true;
                }
            }
        }
        self.hover = new;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn mk_row(win: u32, title: &str, pid: u32, culprit: bool, prot: Protection) -> Row {
        Row {
            win,
            title: title.to_string(),
            app: title.to_string(),
            appid: String::new(),
            pid,
            pid_start: Some(10),
            owner: pid,
            owner_start: Some(10),
            sure: true,
            hint: String::new(),
            kind: if culprit { "hung" } else { "window" },
            window_hidden: false,
            protection: prot,
            group: Vec::new(),
            group_root: None,
            group_starts: HashMap::new(),
            culprit,
            state: String::new(),
            age: if culprit { 5.0 } else { 0.0 },
        }
    }

    fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
        a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
    }

    #[test]
    fn test_no_overlaps_on_4k_and_short_screens() {
        for &(w, h, s) in &[(3840, 2160, 2.0f32), (1920, 1080, 1.0), (1366, 768, 1.0), (1280, 720, 1.0)] {
            let mut m = Model::new(w, h, s, None);
            m.raw_kbd = true;
            m.raw_ptr = true;
            m.status = "Status line".into();
            let rows: Vec<Row> = (0..8)
                .map(|i| mk_row(i + 1, &format!("App {i}"), 1000 + i, i == 0, Protection::None))
                .collect();
            m.set_rows(rows);

            let items = m.layout();
            let cancel = items.iter().find(|it| it.id == "cancel").map(|it| it.rect);
            let warn = m.warning_rect();
            let stat = m.status_rect();
            assert!(cancel.is_some());
            assert!(warn.is_some());
            if let (Some(c), Some(wr)) = (cancel, warn) {
                assert!(!rects_overlap(c, wr), "overlap cancel/warn on {w}x{h}@{s}");
                assert!(
                    stat.1 + stat.3 <= c.1 + m.px(8),
                    "status overlaps cancel on {w}x{h}@{s}: stat={stat:?} cancel={c:?}"
                );
            }
        }
    }

    #[test]
    fn test_focus_scrolling_and_accels() {
        let mut m = Model::new(3840, 2160, 2.0, None);
        let rows: Vec<Row> = (0..8)
            .map(|i| mk_row(i + 1, &format!("App {i}"), 2000 + i, false, Protection::None))
            .collect();
        m.set_rows(rows);
        assert_eq!(m.focus, "lock");
        assert!(!m.focus_visible);

        // First Return only shows focus frame (classic behavior)
        assert_eq!(m.key(XK_RETURN, true), None);
        assert!(m.focus_visible);
        // Second Return activates Lock
        assert_eq!(m.key(XK_RETURN, true), Some("lock".to_string()));

        // Digit 2 focuses force:1
        assert_eq!(m.key(0x32, true), None);
        assert_eq!(m.focus, "force:1");

        // Scroll down
        assert!(m.scroll(1));
        assert_eq!(m.top, 1);

        // Power menu open/close with Escape
        m.power_open = true;
        m.focus_to("power:shutdown", true);
        assert_eq!(m.escape(), None);
        assert!(!m.power_open);
        assert_eq!(m.focus, "power");

        // Escape on main -> cancel
        assert_eq!(m.escape(), Some("cancel".to_string()));
    }

    #[test]
    fn test_power_menu_single_highlight_hover_and_keys() {
        // QA 2026-12-04: hover and keyboard focus lit two different power-menu rows at once.
        let mut m = Model::new(3840, 2160, 2.0, None);
        m.power_open = true;
        m.focus_to(POWER_ROWS[0].0, true);
        let menu: Vec<Item> = m.layout().into_iter().filter(|it| it.kind == "menu").collect();
        assert!(menu.len() >= 3);
        let center = |it: &Item| (it.rect.0 + it.rect.2 / 2, it.rect.1 + it.rect.3 / 2);

        // Hovering the 2nd row moves focus there: one lit row, Enter acts on it.
        let (x, y) = center(&menu[1]);
        assert!(m.motion(x, y));
        assert_eq!(m.hover.as_deref(), Some(menu[1].id.as_str()));
        assert_eq!(m.focus, menu[1].id);
        assert_eq!(m.key(XK_RETURN, true), Some(menu[1].id.clone()));

        // Keyboard takes the highlight back from the mouse.
        m.power_open = true;
        m.focus_to(&menu[1].id, true);
        assert!(m.motion(x, y) || m.hover.is_some());
        m.key(XK_DOWN, true);
        assert_eq!(m.focus, menu[2].id);
        assert_eq!(m.hover, None, "stale hover must not stay lit next to focus");
    }

    #[test]
    fn test_open_confirm_clears_stale_status() {
        // QA 2026-12-04: "Dry-run mode: no process was signalled." from an earlier Force kill
        // stayed under the new "End …?" question (and after Esc on it).
        let mut m = Model::new(3840, 2160, 2.0, None);
        let row = mk_row(7, "Hung App", 4242, true, Protection::None);
        m.set_rows(vec![row.clone()]);
        m.status = "Dry-run mode: no process was signalled.".into();
        m.hover = Some("lock".into());
        m.open_confirm(
            ConfirmState {
                kind: ConfirmKind::Process {
                    row,
                    has_group: false,
                    no_end: false,
                },
                title: "End Hung App?".into(),
                lines: vec![],
            },
            "confirm:force",
        );
        assert_eq!(m.page, "confirm");
        assert!(m.status.is_empty());
        assert_eq!(m.hover, None);
        assert_eq!(m.focus, "confirm:cancel");
        assert!(m.focus_visible);
        assert!(m.find("confirm:force").is_some());
        assert!(m.find("confirm:cancel").is_some());
    }

    #[test]
    fn test_action_confirm_layout_and_safe_default_focus() {
        let mut m = Model::new(3840, 2160, 2.0, None);
        m.open_confirm(
            ConfirmState {
                kind: ConfirmKind::Action {
                    button_id: "confirm:shutdown",
                    button_label: "Shut down",
                },
                title: "Shut down?".into(),
                lines: vec!["All open apps will be closed.".into()],
            },
            "confirm:shutdown",
        );
        assert_eq!(m.page, "confirm");
        assert_eq!(m.focus, "confirm:cancel");
        assert!(m.find("confirm:shutdown").is_some());
        assert!(m.find("confirm:cancel").is_some());
        assert!(m.find("confirm:end").is_none());
        // Pressing Enter immediately activates safe Cancel, not Shut down.
        assert_eq!(m.key(XK_RETURN, true), Some("confirm:cancel".to_string()));
    }

    #[test]
    fn test_raw_mode_culprit_preselect() {
        let mut m = Model::new(3840, 2160, 2.0, None);
        m.raw_kbd = true;
        m.set_rows(vec![mk_row(1, "Hung Game", 3001, true, Protection::None)]);
        assert_eq!(m.focus, "force:0");
        assert!(m.focus_visible);
        // One key 'f' activates force:0
        assert_eq!(m.key(b'f' as u32, true), Some("force:0".to_string()));
    }

    #[test]
    fn test_main_tile_row_header_and_mouse_up_drag_off() {
        for &(w, h, sc) in &[(3840, 2160, 2.0f32), (1920, 1080, 1.0), (1366, 768, 1.0), (1280, 720, 1.0)] {
            let mut m = Model::new(w, h, sc, None);
            m.set_rows(vec![mk_row(1, "Hung Game", 3001, true, Protection::None)]);
            let tiles: Vec<Item> = m.layout().into_iter().filter(|it| it.kind == "link").collect();
            assert_eq!(tiles.len(), MAIN_LINKS.len());
            for (a, b) in tiles.iter().zip(tiles.iter().skip(1)) {
                assert_eq!(a.rect.1, b.rect.1, "one row on {w}x{h}");
                assert_eq!(a.rect.2, a.rect.3 + m.px(TILE_W - TILE_H), "tile size on {w}x{h}");
                assert!(a.rect.0 + a.rect.2 < b.rect.0, "tiles overlap on {w}x{h}");
            }
            let first = tiles[0].rect;
            let last = tiles[tiles.len() - 1].rect;
            assert!(first.0 >= 0 && last.0 + last.2 <= w, "row fits {w}x{h}");
            let (_hx, hy, _hw, hh) = m.header_rect().unwrap();
            let (_px, py, _pw, ph) = m.panel_rect().unwrap();
            assert!(hy + hh <= py, "header clears the panel on {w}x{h}");
            assert!(py + ph <= first.1, "panel clears the tiles on {w}x{h}");
        }

        let mut m = Model::new(3840, 2160, 2.0, None);
        let lock = m.find("lock").unwrap();
        let (cx, cy) = (lock.rect.0 + lock.rect.2 / 2, lock.rect.1 + lock.rect.3 / 2);
        // Press arms only; dragging off and releasing elsewhere cancels.
        m.press(cx, cy);
        assert_eq!(m.pressed.as_deref(), Some("lock"));
        assert_eq!(m.release(cx, cy - m.px(400)), None);
        assert_eq!(m.pressed, None);
        // Press + release on the same tile fires on the release.
        m.press(cx, cy);
        assert_eq!(m.release(cx, cy), Some("lock".to_string()));
        // Pressing one tile and releasing on another fires neither.
        let tm = m.find("taskmgr").unwrap();
        m.press(cx, cy);
        assert_eq!(m.release(tm.rect.0 + 4, tm.rect.1 + 4), None);
        // Header is hidden in pick mode.
        m.page = "pick";
        assert!(m.header_rect().is_none());
    }
}
