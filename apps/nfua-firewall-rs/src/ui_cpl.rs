//! Main NFUA Firewall window (`NFUA Firewall` / `firewall.cpl`) — modernized with the official
//! **NFUA OS Modern Design Code: C6 — Titanium Neon** (Code C plush shapes + high-contrast dark
//! & clean light surfaces) while preserving 100% of UFW / `io.github.nfuaos.Firewall1` behavior,
//! polkit elevation, agent-session read-only gating, and pixel-exact `TableGeom` clipping invariants.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::{
    draw_checkbox_clipped, draw_radio_clipped, draw_toggle_switch_clipped, FirewallIcons,
};
use crate::model::{
    allowed_apps, rows_for_direction, verdicts, AllowedAppRow, FirewallState, ListeningSocket,
    LiveStatus, NetInfo, Settings, STATE_DIR,
};
use crate::theme::{px, Palette, Rgb};
use crate::ui_draw::{
    button_width, draw_badge_pill_clipped, draw_button_clipped, draw_card_clipped,
    draw_card_tinted_clipped, draw_chevron_clipped, draw_danger_button_clipped,
    draw_search_box_clipped, draw_text_centered_y_clipped, draw_text_elided_cy_clipped,
    draw_text_top_clipped, draw_vscrollbar_clipped, draw_wrapped_clipped, fill_rect_clipped,
    fill_rounded_rect_clipped, measure_wrapped_height, strip_legacy_applet_tags,
    stroke_rect_clipped, stroke_rounded_rect_clipped, PixelTarget, TableGeom, UiRect,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CplPage {
    Status,
    Apps,
    OnOff,
    Defaults,
    Troubleshoot,
}

impl CplPage {
    pub fn from_str(s: &str) -> Self {
        match s {
            "apps" => Self::Apps,
            "onoff" | "notify" => Self::OnOff,
            "defaults" => Self::Defaults,
            "troubleshoot" => Self::Troubleshoot,
            _ => Self::Status,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Apps => "apps",
            Self::OnOff => "onoff",
            Self::Defaults => "defaults",
            Self::Troubleshoot => "troubleshoot",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Status => i18n::tr("NFUA Firewall"),
            Self::Apps => i18n::tr("Allowed Apps"),
            Self::OnOff => i18n::tr("Policies & Alerts"),
            Self::Defaults => i18n::tr("Restore Default Settings"),
            Self::Troubleshoot => i18n::tr("Logs & Network Activity"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppsFilter {
    All,
    Allowed,
    Private,
    Public,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CplCursor {
    Arrow,
    Pointer,
    ResizeEW,
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CplHit {
    Back,
    Refresh,
    Nav(String),
    Launch(String),
    ToggleSwitch,
    KillSwitchOff,
    QuickTile(String),
    AddRule,
    OpenFwProps,
    NetLink(String),
    NetExpand(String),
    // Allowed apps
    ChangeSettings,
    RisksLink,
    AppsSearchBox,
    AppsSearchClear,
    AppsFilterChip(AppsFilter),
    AppRow(String),
    AppCheck(String, bool), // (key, is_private)
    AppDetails,
    AppRemove,
    AllowAnother,
    AppsOk,
    AppsCancel,
    // Customize settings
    OnOffRadio(bool),
    OnOffBlock(String),
    OnOffNotify(String),
    OnOffOk,
    OnOffCancel,
    // Defaults
    RestoreDefaults,
    RestoreCancel,
    // Listening table column divider resize
    ListenColDivider(usize),
}

#[derive(Debug, Clone)]
pub struct HitEntry {
    pub rect: UiRect,
    pub hit: CplHit,
    pub cursor: CplCursor,
}

#[derive(Debug, Clone)]
pub struct OnOffDraft {
    pub on: bool,
    pub block_private: bool,
    pub block_public: bool,
    pub notify_private: bool,
    pub notify_public: bool,
}

#[derive(Debug, Clone, Copy)]
enum CplDrag {
    PageScroll { grab_off: i32 },
    TableScroll { grab_off: i32 },
    ListenCol { col: usize, start_x: i32, start_w: i32 },
}

pub struct CplView {
    pub page: CplPage,
    pub history: Vec<CplPage>,
    pub expanded_private: bool,
    pub expanded_public: bool,
    pub user_expanded: HashSet<String>,
    pub scroll_y: i32,
    pub max_scroll_y: i32,
    pub apps_scroll_y: i32,
    pub apps_max_scroll_y: i32,
    pub apps_table_rect: UiRect,
    pub apps_table_geom: TableGeom,
    pub apps_vscroll: Option<VScrollbar>,
    pub apps_vscroll_thumb: Option<UiRect>,
    pub apps_content_h: i32,
    pub page_vscroll: Option<VScrollbar>,
    pub page_vscroll_track: UiRect,
    pub page_vscroll_thumb: Option<UiRect>,
    pub page_content_h: i32,
    pub page_view_h: i32,
    pub listen_col_widths: [i32; 4],
    drag: Option<CplDrag>,
    pub editing: bool,
    pub edits: HashMap<String, (bool, bool)>,
    pub selected_app_key: Option<String>,
    pub apps_search: String,
    pub apps_search_focused: bool,
    pub apps_filter: AppsFilter,
    pub onoff_draft: Option<OnOffDraft>,
    pub switch_pending: Option<bool>,
    pub hover_x: i32,
    pub hover_y: i32,
    pub hits: Vec<HitEntry>,
    pub content_rect: UiRect,
}

impl CplView {
    pub fn new(initial: CplPage) -> Self {
        Self {
            page: initial,
            history: Vec::new(),
            expanded_private: false,
            expanded_public: false,
            user_expanded: HashSet::new(),
            scroll_y: 0,
            max_scroll_y: 0,
            apps_scroll_y: 0,
            apps_max_scroll_y: 0,
            apps_table_rect: UiRect::default(),
            apps_table_geom: TableGeom::default(),
            apps_vscroll: None,
            apps_vscroll_thumb: None,
            apps_content_h: 0,
            page_vscroll: None,
            page_vscroll_track: UiRect::default(),
            page_vscroll_thumb: None,
            page_content_h: 0,
            page_view_h: 0,
            listen_col_widths: [164, 58, 54, 108],
            drag: None,
            editing: false,
            edits: HashMap::new(),
            selected_app_key: None,
            apps_search: String::new(),
            apps_search_focused: false,
            apps_filter: AppsFilter::All,
            onoff_draft: None,
            switch_pending: None,
            hover_x: -1,
            hover_y: -1,
            hits: Vec::new(),
            content_rect: UiRect::default(),
        }
    }

    pub fn show_page(&mut self, page: CplPage, remember: bool) {
        if remember && page != self.page {
            self.history.push(self.page);
        }
        if page != self.page {
            self.edits.clear();
            self.editing = false;
            self.apps_search_focused = false;
            self.onoff_draft = None;
            self.scroll_y = 0;
            self.apps_scroll_y = 0;
            self.drag = None;
        }
        self.page = page;
    }

    pub fn go_back(&mut self) {
        if let Some(prev) = self.history.pop() {
            self.show_page(prev, false);
        }
    }

    pub fn ensure_onoff_draft(&mut self, state: &FirewallState, settings: &Settings) {
        if self.onoff_draft.is_none() {
            self.onoff_draft = Some(OnOffDraft {
                on: state.enabled,
                block_private: state.block_all.private,
                block_public: state.block_all.public,
                notify_private: settings.notify_private,
                notify_public: settings.notify_public,
            });
        }
    }

    fn push_hit(&mut self, rect: UiRect, clip: UiRect, hit: CplHit, cursor: CplCursor) {
        let clipped = rect.intersect(clip);
        if !clipped.is_empty() {
            self.hits.push(HitEntry {
                rect: clipped,
                hit,
                cursor,
            });
        }
    }

    pub fn hit_test(&self, x: i32, y: i32) -> Option<&HitEntry> {
        self.hits.iter().rev().find(|h| h.rect.contains(x, y))
    }

    pub fn cursor_at(&self, x: i32, y: i32) -> CplCursor {
        if let Some(CplDrag::ListenCol { .. }) = self.drag {
            return CplCursor::ResizeEW;
        }
        if self.drag.is_some() {
            return CplCursor::Arrow;
        }
        self.hit_test(x, y)
            .map(|h| h.cursor)
            .unwrap_or(CplCursor::Arrow)
    }

    /// Start scrollbar thumb drag, scrollbar track page-jump, or column divider drag on ButtonPress.
    /// Returns `true` if the press was consumed.
    pub fn begin_drag(&mut self, x: i32, y: i32) -> bool {
        if let Some(HitEntry {
            hit: CplHit::ListenColDivider(col),
            ..
        }) = self.hit_test(x, y)
        {
            let col = *col;
            if col < self.listen_col_widths.len() {
                self.drag = Some(CplDrag::ListenCol {
                    col,
                    start_x: x,
                    start_w: self.listen_col_widths[col],
                });
                return true;
            }
        }
        if let Some(sb) = self.apps_vscroll {
            if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                if let Some(ns) = jumped {
                    self.apps_scroll_y = ns;
                }
                self.drag = Some(CplDrag::TableScroll { grab_off });
                return true;
            }
        }
        if let Some(sb) = self.page_vscroll {
            if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                if let Some(ns) = jumped {
                    self.scroll_y = ns;
                }
                self.drag = Some(CplDrag::PageScroll { grab_off });
                return true;
            }
        }
        false
    }

    pub fn update_drag(&mut self, x: i32, y: i32, scale: f32) -> bool {
        let Some(d) = self.drag else {
            return false;
        };
        match d {
            CplDrag::TableScroll { grab_off } => {
                if let Some(sb) = self.apps_vscroll {
                    self.apps_scroll_y = sb.drag_scroll(y, grab_off);
                }
            }
            CplDrag::PageScroll { grab_off } => {
                if let Some(sb) = self.page_vscroll {
                    self.scroll_y = sb.drag_scroll(y, grab_off);
                }
            }
            CplDrag::ListenCol {
                col,
                start_x,
                start_w,
            } => {
                let d_logical = ((x - start_x) as f32 / scale.max(0.5)).round() as i32;
                let min_w = match col {
                    0 => 84,
                    1 => 46,
                    2 => 44,
                    _ => 72,
                };
                self.listen_col_widths[col] = (start_w + d_logical).clamp(min_w, 340);
            }
        }
        true
    }

    pub fn end_drag(&mut self) -> bool {
        self.drag.take().is_some()
    }

    pub fn scroll_by(&mut self, delta: i32, x: i32, y: i32) {
        if matches!(self.page, CplPage::Apps | CplPage::Troubleshoot)
            && self.apps_table_rect.contains(x, y)
            && self.apps_max_scroll_y > 0
        {
            self.apps_scroll_y = (self.apps_scroll_y + delta).clamp(0, self.apps_max_scroll_y);
        } else {
            self.scroll_y = (self.scroll_y + delta).clamp(0, self.max_scroll_y);
        }
    }

    pub fn is_net_expanded(&self, prof: &str, state: &FirewallState, has_active: bool) -> bool {
        if self.user_expanded.contains(prof) {
            if prof == "private" {
                self.expanded_private
            } else {
                self.expanded_public
            }
        } else {
            has_active && (!state.is_live_active() || state.block_all.get(prof))
        }
    }

    pub fn toggle_net_expand(&mut self, prof: &str, was: bool) {
        self.user_expanded.insert(prof.to_string());
        if prof == "private" {
            self.expanded_private = !was;
        } else {
            self.expanded_public = !was;
        }
    }

    pub fn changed_apps(&self, state: &FirewallState) -> Vec<(String, bool, bool, String)> {
        let rows = allowed_apps(state);
        let mut out = Vec::new();
        for (key, &(pv, pb)) in &self.edits {
            if let Some(a) = rows.iter().find(|r| &r.key == key) {
                if (pv, pb) != (a.private, a.public) {
                    out.push((key.clone(), pv, pb, a.name.clone()));
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        settings: &Settings,
        net_info: &HashMap<String, NetInfo>,
        socks: &[ListeningSocket],
        gate: Option<&str>,
        read_error: Option<&str>,
        busy_title: Option<&str>,
        scale: f32,
        pal: &Palette,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        self.hits.clear();
        self.apps_table_rect = UiRect::default();
        self.apps_table_geom = TableGeom::default();
        self.apps_vscroll = None;
        self.apps_vscroll_thumb = None;
        self.apps_content_h = 0;
        self.page_vscroll = None;
        self.page_vscroll_track = UiRect::default();
        self.page_vscroll_thumb = None;
        surf.clear(pal.cp_page);

        // 1. Sleek Left Navigation Sidebar (#0c0e13 dark / #eff1f6 light)
        let adv_nav_lbl = strip_legacy_applet_tags(i18n::tr("Advanced Security (wf.msc)"));
        let nav_lbls = [
            i18n::tr("Overview"),
            i18n::tr("Inbound Rules"),
            i18n::tr("Outbound Rules"),
            i18n::tr("Allowed Apps"),
            i18n::tr("Policies & Alerts"),
            i18n::tr("Logs & Activity"),
            i18n::tr("Restore Defaults"),
            adv_nav_lbl.as_str(),
        ];
        let max_nav_w = nav_lbls
            .iter()
            .map(|l| text.measure_width(l, 12.5, scale, FontRole::UiBold))
            .max()
            .unwrap_or(0);
        let nav_w = px(236, scale)
            .max(max_nav_w + px(88, scale))
            .min(w * 2 / 5)
            .min(w / 3);
        let nav_w = if max_nav_w + px(88, scale) > px(236, scale) {
            px(236, scale).max(max_nav_w + px(88, scale)).min((w * 2 / 5).max(px(236, scale)))
        } else {
            nav_w
        };
        self.draw_nav(surf, text, icons, state, nav_w, 0, h, scale, pal);

        // 2. Right Content Area
        let page_x = nav_w;
        let page_w = (w - nav_w).max(1);
        let mut body_top = 0;

        // Busy banner (when polkit administrator prompt is pending)
        if let Some(bt) = busy_title {
            let bh = px(32, scale);
            let busy_clip = UiRect::new(page_x, body_top, page_w, bh);
            let line_t = px(1, scale).max(1);
            fill_rect_clipped(surf, busy_clip, busy_clip, pal.cp_busy_bg);
            fill_rect_clipped(
                surf,
                UiRect::new(page_x, body_top + bh - line_t, page_w, line_t),
                busy_clip,
                pal.cp_busy_line,
            );
            let ic_sz = px(16, scale);
            icons.blit_clipped(
                surf,
                page_x + px(14, scale),
                body_top + (bh - ic_sz) / 2,
                busy_clip,
                "shield_uac",
                ic_sz as u32,
                pal,
            );
            let msg = if i18n::current_locale() == "en" {
                format!("{bt}: waiting for your permission (administrator password prompt)\u{2026}")
            } else {
                format!("{bt}: {} ({})\u{2026}", i18n::tr("Permissions"), i18n::tr("Administrator"))
            };
            draw_text_elided_cy_clipped(
                surf,
                text,
                page_x + px(38, scale),
                body_top,
                bh,
                (page_w - px(52, scale)).max(20),
                busy_clip,
                &msg,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
            body_top += bh;
        }

        let body_h = (h - body_top).max(1);
        let page_clip = UiRect::new(page_x, body_top, page_w, body_h);
        self.content_rect = page_clip;
        self.page_view_h = body_h;
        fill_rect_clipped(surf, page_clip, page_clip, pal.cp_page);

        let pad_x = px(24, scale);
        let pad_y = px(18, scale);
        let sb_w = px(14, scale);
        let inner_x = page_x + pad_x;
        let inner_w = (page_w - 2 * pad_x - sb_w).max(px(260, scale));
        let start_y = body_top + pad_y - self.scroll_y;
        let content_clip = UiRect::new(page_x, body_top, (page_w - sb_w).max(1), body_h);

        let end_y = match self.page {
            CplPage::Status => self.draw_page_status(
                surf, text, icons, state, settings, net_info, gate, read_error,
                inner_x, start_y, inner_w, content_clip, scale, pal,
            ),
            CplPage::Apps => self.draw_page_apps(
                surf, text, icons, state, gate, read_error,
                inner_x, start_y, inner_w, content_clip, scale, pal,
            ),
            CplPage::OnOff => {
                self.ensure_onoff_draft(state, settings);
                self.draw_page_onoff(
                    surf, text, icons, gate, read_error,
                    inner_x, start_y, inner_w, content_clip, scale, pal,
                )
            }
            CplPage::Defaults => self.draw_page_defaults(
                surf, text, icons, gate, read_error,
                inner_x, start_y, inner_w, content_clip, scale, pal,
            ),
            CplPage::Troubleshoot => self.draw_page_troubleshoot(
                surf, text, icons, state, net_info, socks,
                inner_x, start_y, inner_w, content_clip, scale, pal,
            ),
        };

        let content_h = (end_y - start_y) + pad_y * 2;
        self.page_content_h = content_h;
        self.max_scroll_y = (content_h - body_h).max(0);
        if self.scroll_y > self.max_scroll_y {
            self.scroll_y = self.max_scroll_y;
        }
        if self.max_scroll_y > 0 {
            let sb_rect = UiRect::new(w - sb_w, body_top, sb_w, body_h);
            self.page_vscroll_track = sb_rect;
            let min_thumb = (sb_rect.w * 2).max(24).min(sb_rect.h);
            let min_hit_w = (14.0 * scale).round() as i32;
            self.page_vscroll = VScrollbar::compute(
                sb_rect.x, sb_rect.y, sb_rect.w, sb_rect.h,
                body_h, content_h, self.scroll_y, min_thumb, min_hit_w,
            );
            let hov = self.page_vscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(CplDrag::PageScroll { .. }));
            self.page_vscroll_thumb = draw_vscrollbar_clipped(
                surf, sb_rect, page_clip, content_h, body_h, self.scroll_y, hov, pal,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_nav<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        nav_w: i32,
        top: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let nav_clip = UiRect::new(0, top, nav_w, h);
        fill_rect_clipped(surf, nav_clip, nav_clip, pal.cp_nav);
        let line_t = px(1, scale).max(1);
        fill_rect_clipped(
            surf,
            UiRect::new(nav_w - line_t, top, line_t, h),
            nav_clip,
            pal.cp_nav_line,
        );
        let inner_clip = UiRect::new(0, top, (nav_w - line_t).max(0), h);

        let pad_x = px(12, scale);
        let mut cy = top + px(16, scale);
        let item_w = (nav_w - pad_x * 2).max(40);

        // Brand Header
        let brand_ic = px(26, scale);
        let brand_h = px(34, scale);
        icons.blit_clipped(
            surf,
            pad_x + px(4, scale),
            cy + (brand_h - brand_ic) / 2,
            inner_clip,
            "app",
            brand_ic as u32,
            pal,
        );
        let btx = pad_x + px(4, scale) + brand_ic + px(10, scale);
        let btw = (nav_w - btx - pad_x).max(20);
        draw_text_elided_cy_clipped(
            surf,
            text,
            btx,
            cy,
            px(19, scale),
            btw,
            inner_clip,
            i18n::tr("NFUA Firewall"),
            14.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        draw_text_elided_cy_clipped(
            surf,
            text,
            btx,
            cy + px(18, scale),
            px(16, scale),
            btw,
            inner_clip,
            i18n::tr("Firewall Protection"),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
        );
        cy += brand_h + px(14, scale);

        // Compute rule counts for Inbound / Outbound badges
        let in_count = rows_for_direction(state, "in").len();
        let out_count = rows_for_direction(state, "out").len();

        let adv_nav_lbl = strip_legacy_applet_tags(i18n::tr("Advanced Security (wf.msc)"));
        type SidebarNavItem<'a> = (&'a str, &'a str, &'a str, Option<CplPage>, Option<usize>);
        let items: &[SidebarNavItem<'_>] = &[
            (
                "status",
                i18n::tr("Overview"),
                if state.is_live_active() { "shield_on" } else { "shield_amber" },
                Some(CplPage::Status),
                None,
            ),
            ("adv_in", i18n::tr("Inbound Rules"), "inbound", None, Some(in_count)),
            ("adv_out", i18n::tr("Outbound Rules"), "outbound", None, Some(out_count)),
            ("apps", i18n::tr("Allowed Apps"), "wall", Some(CplPage::Apps), None),
            ("onoff", i18n::tr("Policies & Alerts"), "bell", Some(CplPage::OnOff), None),
            (
                "troubleshoot",
                i18n::tr("Logs & Activity"),
                "activity",
                Some(CplPage::Troubleshoot),
                None,
            ),
            ("defaults", i18n::tr("Restore Defaults"), "restore", Some(CplPage::Defaults), None),
            ("advanced", adv_nav_lbl.as_str(), "shield_uac", None, None),
        ];

        let row_h = px(34, scale);
        let gap_y = px(4, scale);
        let ic_sz = px(16, scale);
        let bar_w = px(pal.tok.accent_bar_w, scale).max(3);
        let pill_r = ModernTokens::radius_px(pal.tok.r_tile, item_w, row_h, scale);

        // Reserve bottom area for live status badge + "See also" links
        let footer_h = px(108, scale);
        let nav_list_clip =
            UiRect::new(0, top, (nav_w - line_t).max(0), (h - footer_h).max(0)).intersect(inner_clip);

        for &(href, label, icon, active_page, count_opt) in items {
            let r = UiRect::new(pad_x, cy, item_w, row_h);
            let active = active_page == Some(self.page);
            let hov = r.intersect(nav_list_clip).contains(self.hover_x, self.hover_y);

            if active {
                fill_rounded_rect_clipped(surf, r, pill_r, nav_list_clip, pal.tok.accent_soft);
                let bar_h = (row_h - px(14, scale)).max(px(12, scale));
                let bar_r = UiRect::new(
                    r.x + px(4, scale),
                    r.y + (row_h - bar_h) / 2,
                    bar_w,
                    bar_h,
                );
                fill_rounded_rect_clipped(
                    surf,
                    bar_r,
                    if pal.corner_style.is_rounded() { bar_w / 2 } else { 0 },
                    nav_list_clip,
                    pal.tok.accent,
                );
            } else if hov {
                fill_rounded_rect_clipped(surf, r, pill_r, nav_list_clip, pal.tok.hover);
            }

            let ix = r.x + px(14, scale);
            icons.blit_clipped(
                surf,
                ix,
                r.y + (row_h - ic_sz) / 2,
                nav_list_clip,
                icon,
                ic_sz as u32,
                pal,
            );

            let badge_w = if let Some(cnt) = count_opt {
                let s = cnt.to_string();
                let bw = (text.measure_width(&s, 10.5, scale, FontRole::UiBold) + px(12, scale))
                    .max(px(24, scale));
                let bh = px(18, scale);
                let br = UiRect::new(
                    r.right() - px(8, scale) - bw,
                    r.y + (row_h - bh) / 2,
                    bw,
                    bh,
                );
                draw_badge_pill_clipped(
                    surf,
                    text,
                    br,
                    nav_list_clip,
                    &s,
                    pal.tok.card2,
                    Some(pal.tok.border),
                    pal.tok.muted,
                    10.5,
                    true,
                    scale,
                    pal.corner_style.is_rounded(),
                );
                bw + px(12, scale)
            } else {
                px(10, scale)
            };

            let tx = ix + ic_sz + px(9, scale);
            let tw = (r.right() - tx - badge_w).max(20);
            draw_text_elided_cy_clipped(
                surf,
                text,
                tx,
                r.y,
                row_h,
                tw,
                nav_list_clip,
                label,
                12.5,
                scale,
                if active {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                },
                if active || hov { pal.tok.text } else { pal.tok.muted },
            );

            self.push_hit(r, nav_list_clip, CplHit::Nav(href.into()), CplCursor::Pointer);
            cy += row_h + gap_y;
        }

        // Bottom pinned Live Firewall Status Badge + See Also links
        let foot_top = (top + h - footer_h).max(cy + px(8, scale));
        fill_rect_clipped(
            surf,
            UiRect::new(pad_x, foot_top, item_w, line_t),
            inner_clip,
            pal.tok.border,
        );

        let badge_y = foot_top + px(12, scale);
        let badge_h = px(36, scale);
        let badge_r = UiRect::new(pad_x, badge_y, item_w, badge_h);
        let st_col = if state.is_live_active() {
            pal.tok.success
        } else {
            pal.tok.warning
        };
        let st_bg = mix_rgb(pal.tok.card2, st_col, if pal.is_light { 0.12 } else { 0.16 });
        let st_border = mix_rgb(pal.tok.border, st_col, 0.50);
        let br_rad = ModernTokens::radius_px(pal.tok.r_pill, badge_r.w, badge_r.h, scale);
        fill_rounded_rect_clipped(surf, badge_r, br_rad, inner_clip, st_bg);
        stroke_rounded_rect_clipped(surf, badge_r, br_rad, line_t, inner_clip, st_border);

        // Live status indicator dot
        let dot_sz = px(9, scale).max(6);
        let dot_r = UiRect::new(
            badge_r.x + px(13, scale),
            badge_r.y + (badge_h - dot_sz) / 2,
            dot_sz,
            dot_sz,
        );
        fill_rounded_rect_clipped(
            surf,
            dot_r,
            if pal.corner_style.is_rounded() { dot_sz / 2 } else { 0 },
            inner_clip,
            st_col,
        );

        let st_txt = crate::status_short_in(i18n::current_locale(), state.live_status());
        draw_text_elided_cy_clipped(
            surf,
            text,
            dot_r.right() + px(8, scale),
            badge_r.y,
            badge_h,
            (badge_r.right() - dot_r.right() - px(16, scale)).max(20),
            inner_clip,
            st_txt,
            12.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        self.push_hit(badge_r, inner_clip, CplHit::Nav("status".into()), CplCursor::Pointer);

        // Compact "See also" tool links
        let link_y = badge_y + badge_h + px(14, scale);
        let link_h = px(24, scale);
        let half_w = (item_w - px(6, scale)) / 2;
        for (idx, &(label, cmd)) in [
            (i18n::tr("Services"), "nfua-services"),
            (i18n::tr("Event Viewer"), "nfua-eventviewer"),
        ]
        .iter()
        .enumerate()
        {
            let lx = pad_x + idx as i32 * (half_w + px(6, scale));
            let lw = if idx == 1 { pad_x + item_w - lx } else { half_w };
            let lr = UiRect::new(lx, link_y, lw, link_h);
            let hov = lr.intersect(inner_clip).contains(self.hover_x, self.hover_y);
            let rad = ModernTokens::radius_px(pal.tok.r_pill, lr.w, lr.h, scale);
            fill_rounded_rect_clipped(
                surf,
                lr,
                rad,
                inner_clip,
                if hov { pal.tok.hover } else { pal.tok.card },
            );
            stroke_rounded_rect_clipped(surf, lr, rad, line_t, inner_clip, pal.tok.border);
            let tw = text.measure_width(label, 11.0, scale, FontRole::UiRegular);
            draw_text_elided_cy_clipped(
                surf,
                text,
                lr.x + ((lr.w - tw) / 2).max(px(6, scale)),
                lr.y,
                lr.h,
                (lr.w - px(10, scale)).max(10),
                lr.intersect(inner_clip),
                label,
                11.0,
                scale,
                FontRole::UiRegular,
                if hov { pal.tok.text } else { pal.tok.muted },
            );
            self.push_hit(lr, inner_clip, CplHit::Launch(cmd.into()), CplCursor::Pointer);
        }
    }

    /// Reusable modern page header row with bold title + optional Back pill + Refresh pill.
    #[allow(clippy::too_many_arguments)]
    fn draw_page_header<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        title: &str,
        x: i32,
        y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let hdr_h = px(32, scale);
        let btn_h = px(28, scale);
        let btn_y = y + (hdr_h - btn_h) / 2;

        // Right-aligned Refresh pill
        let ref_lbl = i18n::tr("Refresh");
        let ref_w = button_width(text, ref_lbl, true, scale);
        let ref_r = UiRect::new(x + w - ref_w, btn_y, ref_w, btn_h);
        let ref_hov = ref_r.intersect(clip).contains(self.hover_x, self.hover_y);
        draw_button_clipped(
            surf,
            text,
            icons,
            ref_r,
            clip,
            ref_lbl,
            Some("refresh"),
            true,
            ref_hov,
            false,
            scale,
            pal,
        );
        self.push_hit(ref_r, clip, CplHit::Refresh, CplCursor::Pointer);

        let mut tx = x;
        if !self.history.is_empty() {
            let back_sz = btn_h;
            let back_r = UiRect::new(tx, btn_y, back_sz, back_sz);
            let bhov = back_r.intersect(clip).contains(self.hover_x, self.hover_y);
            let rad = pal.pill_radius(back_r.w, back_r.h, scale);
            fill_rounded_rect_clipped(
                surf,
                back_r,
                rad,
                clip,
                if bhov { pal.tok.hover } else { pal.tok.card2 },
            );
            stroke_rounded_rect_clipped(
                surf,
                back_r,
                rad,
                px(1, scale).max(1),
                clip,
                pal.tok.border,
            );
            let ic_sz = px(14, scale);
            icons.blit_clipped(
                surf,
                back_r.x + (back_sz - ic_sz) / 2,
                back_r.y + (back_sz - ic_sz) / 2,
                clip,
                "back",
                ic_sz as u32,
                pal,
            );
            self.push_hit(back_r, clip, CplHit::Back, CplCursor::Pointer);
            tx += back_sz + px(10, scale);
        }

        let title_w = (ref_r.x - tx - px(12, scale)).max(40);
        draw_text_elided_cy_clipped(
            surf,
            text,
            tx,
            y,
            hdr_h,
            title_w,
            UiRect::new(tx, y, title_w, hdr_h).intersect(clip),
            title,
            19.5,
            scale,
            FontRole::UiBold,
            pal.cp_head,
        );

        y + hdr_h + px(14, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_note_box<S: PixelTarget>(
        &self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        gate: Option<&str>,
        read_error: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let note_raw = if let Some(err) = read_error {
            if !state.note.is_empty() {
                state.note.as_str()
            } else {
                err
            }
        } else if let Some(g) = gate {
            g
        } else {
            return y;
        };

        let note = i18n::tr_dyn(note_raw);
        let pad = px(12, scale);
        let ic_sz = px(16, scale);
        let tx = x + pad + ic_sz + px(10, scale);
        let tw = (w - pad * 2 - ic_sz - px(10, scale)).max(40);
        let th = measure_wrapped_height(text, &note, tw, 12.0, scale, FontRole::UiRegular);
        let box_h = th.max(ic_sz) + pad * 2;
        let box_r = UiRect::new(x, y, w, box_h);
        if !box_r.intersect(clip).is_empty() {
            draw_card_tinted_clipped(
                surf,
                box_r,
                clip,
                pal.cp_warn_bg,
                pal.cp_warn_line,
                scale,
                &pal.tok,
            );
            icons.blit_clipped(surf, x + pad, y + pad, clip, "info", ic_sz as u32, pal);
            draw_wrapped_clipped(
                surf,
                text,
                tx,
                y + pad,
                tw,
                clip,
                &note,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
                false,
            );
        }
        y + box_h + px(12, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_status<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        settings: &Settings,
        net_info: &HashMap<String, NetInfo>,
        gate: Option<&str>,
        read_error: Option<&str>,
        x: i32,
        mut y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        y = self.draw_page_header(
            surf,
            text,
            icons,
            i18n::tr("Firewall Overview"),
            x,
            y,
            w,
            clip,
            scale,
            pal,
        );

        // 1. Hero Protection Card (12 lpx rounded card + master toggle + pill quick actions)
        y = self.draw_hero_card(surf, text, icons, state, gate, x, y, w, clip, scale, pal);

        // 2. VPN Kill Switch banner (when active)
        if state.kill_switch.active {
            let pad = px(12, scale);
            let ic_sz = px(18, scale);
            let btn_lbl = i18n::tr("Turn off Kill Switch");
            let bw = button_width(text, btn_lbl, false, scale);
            let bh = px(30, scale);
            let name = if state.kill_switch.vpn_name.is_empty() {
                i18n::tr("VPN")
            } else {
                state.kill_switch.vpn_name.as_str()
            };
            let lan_txt = if state.kill_switch.allow_lan {
                i18n::tr("local network allowed")
            } else {
                i18n::tr("local network blocked")
            };
            let ks_enforcing = state.is_live_active();
            let msg = if ks_enforcing {
                if i18n::current_locale() == "en" {
                    format!(
                        "VPN Kill Switch is active ({name}; {lan_txt}): outgoing traffic outside the VPN is blocked."
                    )
                } else {
                    format!(
                        "{}: {name} ({lan_txt}). {}",
                        i18n::tr("VPN Kill Switch"),
                        i18n::tr("While the Kill Switch is active, all outgoing Internet traffic outside the VPN tunnel is blocked by NFUA Firewall.")
                    )
                }
            } else if state.live_status() == LiveStatus::Unknown {
                format!(
                    "{}: {name} — {}.",
                    i18n::tr("VPN Kill Switch"),
                    i18n::tr("Firewall Status Unknown")
                )
            } else if i18n::current_locale() == "en" {
                format!(
                    "VPN Kill Switch ({name}) is paused while NFUA Firewall is Off: traffic outside the VPN is NOT currently blocked."
                )
            } else {
                format!(
                    "{}: {name} — {}.",
                    i18n::tr("VPN Kill Switch"),
                    i18n::tr("Firewall Off")
                )
            };
            let (bg_col, line_col) = if ks_enforcing {
                (pal.cp_warn_bg, pal.cp_warn_line)
            } else {
                (
                    mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.10 } else { 0.18 }),
                    pal.tok.danger,
                )
            };
            let tw = (w - pad * 3 - ic_sz - bw - px(10, scale)).max(60);
            let th = measure_wrapped_height(text, &msg, tw, 12.0, scale, FontRole::UiRegular);
            let box_h = th.max(bh) + pad * 2;
            let box_r = UiRect::new(x, y, w, box_h);
            if !box_r.intersect(clip).is_empty() {
                draw_card_tinted_clipped(
                    surf,
                    box_r,
                    clip,
                    bg_col,
                    line_col,
                    scale,
                    &pal.tok,
                );
                icons.blit_clipped(
                    surf,
                    x + pad,
                    y + (box_h - ic_sz) / 2,
                    clip,
                    if ks_enforcing { "shield_uac" } else { "warning" },
                    ic_sz as u32,
                    pal,
                );
                draw_wrapped_clipped(
                    surf,
                    text,
                    x + pad + ic_sz + px(10, scale),
                    y + pad,
                    tw,
                    clip,
                    &msg,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_text,
                    false,
                );
                let br = UiRect::new(x + w - pad - bw, y + (box_h - bh) / 2, bw, bh);
                let en = gate.is_none() && self.switch_pending.is_none();
                let hov = en && br.intersect(clip).contains(self.hover_x, self.hover_y);
                draw_danger_button_clipped(
                    surf, text, icons, br, clip, btn_lbl, None, en, hov, scale, pal,
                );
                if en {
                    self.push_hit(br, clip, CplHit::KillSwitchOff, CplCursor::Pointer);
                }
            }
            y += box_h + px(12, scale);
        }

        // 3. Read-only / Error notice banner
        y = self.draw_note_box(surf, text, icons, state, gate, read_error, x, y, w, clip, scale, pal);

        // 4. Quick Stats Row (Inbound Rules, Outbound Rules, Logging Level)
        y = self.draw_stats_row(surf, text, icons, state, x, y, w, clip, scale, pal);

        // 5. Default Policy Summary Card (Inbound & Outbound segmented Block | Allow)
        y = self.draw_policy_summary_card(surf, text, icons, state, x, y, w, clip, scale, pal);

        // 6. Network Profile Cards (Private & Guest/Public)
        let sec_h = draw_text_top_clipped(
            surf,
            text,
            x,
            y,
            UiRect::new(x, y, w, px(22, scale)).intersect(clip),
            i18n::tr("Network Profiles"),
            13.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        )
        .1;
        y += sec_h + px(8, scale);

        let pub_card_title = if i18n::current_locale() == "en" {
            "Guest or Public Networks"
        } else {
            i18n::tr("Public Network")
        };
        for &(prof, title) in &[
            ("private", i18n::tr("Private Networks")),
            ("public", pub_card_title),
        ] {
            y = self.draw_net_bar(
                surf, text, icons, state, settings, net_info, prof, title,
                x, y, w, clip, scale, pal,
            );
        }
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_hero_card<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let on = state.is_live_active();
        let live = state.live_status();
        let lang = i18n::current_locale();
        let status_col = if on { pal.tok.success } else { pal.tok.warning };
        let in_word = if state.block_all.any() {
            i18n::tr("Block all inbound")
        } else if state.defaults.incoming == "accept" {
            i18n::tr("Allow inbound")
        } else {
            i18n::tr("Block inbound")
        };
        let out_word = if on && state.kill_switch.active {
            i18n::tr("VPN Kill Switch")
        } else if state.defaults.outgoing == "accept" {
            i18n::tr("Allow outbound")
        } else {
            i18n::tr("Block outbound")
        };
        let policy_summary = format!("{in_word}  \u{00b7}  {out_word}");
        let detail_line = if live == LiveStatus::Unknown {
            // Never "Off, everything is let in" for a state that could not be read.
            crate::unknown_detail_in(lang, state)
        } else if on {
            if state.kill_switch.active {
                i18n::tr("While the Kill Switch is active, all outgoing Internet traffic outside the VPN tunnel is blocked by NFUA Firewall.").to_string()
            } else if state.block_all.any() {
                i18n::tr("Strict mode active: blocking every new incoming connection on at least one profile.").to_string()
            } else {
                i18n::tr("Actively filtering unsolicited incoming traffic while permitting allowed apps and rules.").to_string()
            }
        } else {
            match &state.rules {
                Some(r) if r.is_empty() => {
                    i18n::tr("Manual mode: incoming connections are unrestricted. Turning it on prompts which apps to allow.").to_string()
                }
                Some(r) => {
                    if i18n::current_locale() == "en" {
                        format!(
                            "Manual mode: incoming connections are unrestricted. {} configured rules are ready when turned on.",
                            r.len()
                        )
                    } else {
                        format!(
                            "{} ({}: {})",
                            i18n::tr("Manual mode: every incoming connection is currently let in."),
                            i18n::tr("Rule"),
                            r.len()
                        )
                    }
                }
                None => i18n::tr("Manual mode: every incoming connection is currently let in.").to_string(),
            }
        };

        let on_word = i18n::tr("On");
        let off_word = i18n::tr("Off");
        let pad = px(18, scale);
        let halo_sz = px(52, scale);
        let ic_sz = px(32, scale);
        let uac_sz = px(16, scale);
        let sw_w = px(50, scale);
        let sw_h = px(24, scale);
        let lbl_w = px(28, scale).max(
            text.measure_width(on_word, 12.5, scale, FontRole::UiBold)
                .max(text.measure_width(off_word, 12.5, scale, FontRole::UiBold))
                + px(4, scale),
        );
        let pill_pad_x = px(12, scale);
        let pill_pad_y = px(6, scale);
        let toggle_pill_w = pill_pad_x * 2 + uac_sz + px(8, scale) + sw_w + px(8, scale) + lbl_w;
        let toggle_pill_h = sw_h + pill_pad_y * 2;
        let right_block_w = toggle_pill_w;

        let text_x = x + pad + halo_sz + px(16, scale);
        let text_w = (w - (text_x - x) - right_block_w - pad - px(14, scale)).max(120);

        let head_h = px(24, scale);
        let pol_h = measure_wrapped_height(text, &policy_summary, text_w, 12.5, scale, FontRole::UiBold);
        let det_h = measure_wrapped_height(text, &detail_line, text_w, 11.5, scale, FontRole::UiRegular);
        let top_h = (head_h + px(4, scale) + pol_h + px(4, scale) + det_h).max(halo_sz).max(toggle_pill_h);

        let can_add = gate.is_none() && state.rules.is_some();
        let adv_btn_lbl = if i18n::current_locale() == "en" {
            "Advanced Rules".to_string()
        } else {
            strip_legacy_applet_tags(i18n::tr("Advanced Security (wf.msc)"))
        };
        let actions: &[(&str, Option<&str>, bool, bool, CplHit)] = &[
            (i18n::tr("+ Add Rule"), None, can_add, true, CplHit::AddRule),
            (i18n::tr("Allow an App"), Some("wall"), true, false, CplHit::QuickTile("apps".into())),
            (i18n::tr("Restore Defaults"), Some("restore"), true, false, CplHit::QuickTile("defaults".into())),
            (adv_btn_lbl.as_str(), Some("shield_uac"), true, false, CplHit::QuickTile("advanced".into())),
        ];
        struct LaidHeroAction<'a> {
            lbl: &'a str,
            ic: Option<&'a str>,
            en: bool,
            is_prim: bool,
            hit: CplHit,
            bx: i32,
            row_idx: i32,
            bw: i32,
        }
        let footer_btn_h = px(30, scale);
        let btn_gap = px(8, scale);
        let row_gap = px(6, scale);
        let mut bx_sim = x + pad;
        let mut row_idx = 0i32;
        let mut laid_actions: Vec<LaidHeroAction<'_>> = Vec::with_capacity(actions.len());
        for (lbl, ic, en, is_prim, hit) in actions {
            let bw = button_width(text, lbl, ic.is_some(), scale);
            if bx_sim + bw > x + w - pad && bx_sim > x + pad {
                bx_sim = x + pad;
                row_idx += 1;
            }
            laid_actions.push(LaidHeroAction {
                lbl,
                ic: *ic,
                en: *en,
                is_prim: *is_prim,
                hit: hit.clone(),
                bx: bx_sim,
                row_idx,
                bw,
            });
            bx_sim += bw + btn_gap;
        }
        let footer_rows_h = (row_idx + 1) * footer_btn_h + row_idx * row_gap;

        let line_t = px(1, scale).max(1);
        let card_h = pad + top_h + px(14, scale) + line_t + px(12, scale) + footer_rows_h + pad;
        let card_r = UiRect::new(x, y, w, card_h);

        if !card_r.intersect(clip).is_empty() {
            // Active green shield card vs Off amber warning banner
            let card_bg = if on {
                mix_rgb(pal.tok.card, pal.tok.success, if pal.is_light { 0.04 } else { 0.07 })
            } else {
                mix_rgb(pal.tok.card, pal.tok.warning, if pal.is_light { 0.11 } else { 0.15 })
            };
            let card_border = if on {
                mix_rgb(pal.tok.border, pal.tok.success, 0.45)
            } else {
                mix_rgb(pal.tok.border, pal.tok.warning, 0.58)
            };
            draw_card_tinted_clipped(surf, card_r, clip, card_bg, card_border, scale, &pal.tok);

            // Left vertical semantic accent strip inside the hero card
            let bar_w = px(4, scale).max(3);
            let bar_r = UiRect::new(
                card_r.x + px(4, scale),
                card_r.y + pad,
                bar_w,
                top_h,
            );
            fill_rounded_rect_clipped(
                surf,
                bar_r,
                if pal.corner_style.is_rounded() { bar_w / 2 } else { 0 },
                clip,
                status_col,
            );

            // Soft tinted shield halo
            let halo_r = UiRect::new(x + pad, y + pad + (top_h - halo_sz) / 2, halo_sz, halo_sz);
            let halo_bg = mix_rgb(pal.tok.card, status_col, if pal.is_light { 0.16 } else { 0.22 });
            let halo_border = mix_rgb(pal.tok.border, status_col, 0.60);
            let halo_rad = pal.radius(pal.tok.r_card, halo_sz, halo_sz, scale);
            fill_rounded_rect_clipped(surf, halo_r, halo_rad, clip, halo_bg);
            stroke_rounded_rect_clipped(surf, halo_r, halo_rad, line_t, clip, halo_border);
            icons.blit_clipped(
                surf,
                halo_r.x + (halo_sz - ic_sz) / 2,
                halo_r.y + (halo_sz - ic_sz) / 2,
                clip,
                if on { "shield_on" } else { "shield_amber" },
                ic_sz as u32,
                pal,
            );

            // Title + inline status pill
            let mut ty = y + pad;
            let title_str = crate::status_title_in(lang, live);
            let title_w = text.measure_width(title_str, 16.5, scale, FontRole::UiBold);
            let badge_txt = crate::status_badge_in(lang, live);
            let badge_w = text.measure_width(badge_txt, 10.0, scale, FontRole::UiBold) + px(16, scale);
            let badge_h = px(20, scale);
            let title_max = (text_w - badge_w - px(10, scale)).max(60);
            draw_text_elided_cy_clipped(
                surf,
                text,
                text_x,
                ty,
                head_h,
                title_max,
                UiRect::new(text_x, ty, title_max, head_h).intersect(clip),
                title_str,
                16.5,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
            let bx = text_x + title_w.min(title_max) + px(10, scale);
            if bx + badge_w <= text_x + text_w + px(8, scale) {
                let br = UiRect::new(bx, ty + (head_h - badge_h) / 2, badge_w, badge_h);
                draw_badge_pill_clipped(
                    surf,
                    text,
                    br,
                    clip,
                    badge_txt,
                    mix_rgb(pal.tok.card, status_col, if pal.is_light { 0.14 } else { 0.22 }),
                    Some(mix_rgb(pal.tok.border, status_col, 0.55)),
                    status_col,
                    10.0,
                    true,
                    scale,
                    pal.corner_style.is_rounded(),
                );
            }
            ty += head_h + px(4, scale);

            // Policy summary + detail text
            let ph = draw_wrapped_clipped(
                surf,
                text,
                text_x,
                ty,
                text_w,
                clip,
                &policy_summary,
                12.5,
                scale,
                FontRole::UiBold,
                pal.tok.text,
                false,
            );
            ty += ph + px(4, scale);
            draw_wrapped_clipped(
                surf,
                text,
                text_x,
                ty,
                text_w,
                clip,
                &detail_line,
                11.5,
                scale,
                FontRole::UiRegular,
                if on { pal.tok.muted } else { pal.tok.warning },
                false,
            );

            // Right side: clean toggle pill capsule [UAC shield + toggle switch + On/Off label]
            let rx = x + w - pad - toggle_pill_w;
            let mid_y = y + pad + top_h / 2;
            let pill_r = UiRect::new(rx, mid_y - toggle_pill_h / 2, toggle_pill_w, toggle_pill_h);
            let pill_rad = pal.pill_radius(pill_r.w, pill_r.h, scale);
            let enabled = gate.is_none() && state.rules.is_some() && self.switch_pending.is_none();
            let hov = enabled && pill_r.intersect(clip).contains(self.hover_x, self.hover_y);
            let shown_on = self.switch_pending.unwrap_or(on);
            let pill_bg = if hov {
                pal.tok.hover
            } else {
                mix_rgb(pal.tok.card2, status_col, if pal.is_light { 0.06 } else { 0.08 })
            };
            let pill_bdr = if hov {
                pal.tok.accent
            } else {
                mix_rgb(pal.tok.border, status_col, 0.38)
            };
            fill_rounded_rect_clipped(surf, pill_r, pill_rad, clip, pill_bg);
            stroke_rounded_rect_clipped(surf, pill_r, pill_rad, line_t, clip, pill_bdr);

            let uac_x = pill_r.x + pill_pad_x;
            icons.blit_clipped(
                surf,
                uac_x,
                mid_y - uac_sz / 2,
                clip,
                "shield_uac",
                uac_sz as u32,
                pal,
            );
            let sw_x = uac_x + uac_sz + px(8, scale);
            let sw_y = mid_y - sw_h / 2;
            let sw_r = UiRect::new(sw_x, sw_y, sw_w, sw_h);
            draw_toggle_switch_clipped(
                surf,
                sw_r.x,
                sw_r.y,
                sw_r.w,
                sw_r.h,
                clip,
                scale,
                shown_on,
                enabled,
                hov,
                self.switch_pending.is_some(),
                pal,
            );
            if enabled {
                self.push_hit(pill_r, clip, CplHit::ToggleSwitch, CplCursor::Pointer);
            }
            let lbl_x = sw_x + sw_w + px(8, scale);
            draw_text_centered_y_clipped(
                surf,
                text,
                lbl_x,
                mid_y - px(10, scale),
                px(20, scale),
                UiRect::new(lbl_x, mid_y - px(10, scale), lbl_w + px(4, scale), px(20, scale))
                    .intersect(clip),
                if shown_on { on_word } else { off_word },
                12.5,
                scale,
                FontRole::UiBold,
                if shown_on { pal.tok.success } else { pal.tok.warning },
            );

            // Divider + Quick Actions full-pill row(s)
            let div_y = y + pad + top_h + px(14, scale);
            fill_rect_clipped(
                surf,
                UiRect::new(x + pad, div_y, (w - pad * 2).max(0), line_t),
                clip,
                pal.tok.border,
            );
            let by0 = div_y + line_t + px(12, scale);
            for act in laid_actions {
                let by = by0 + act.row_idx * (footer_btn_h + row_gap);
                let br = UiRect::new(act.bx, by, act.bw, footer_btn_h);
                let bhov = act.en && br.intersect(clip).contains(self.hover_x, self.hover_y);
                draw_button_clipped(
                    surf, text, icons, br, clip, act.lbl, act.ic, act.en, bhov, act.is_prim, scale, pal,
                );
                if act.en {
                    self.push_hit(br, clip, act.hit, CplCursor::Pointer);
                }
            }
        }

        y + card_h + px(14, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_stats_row<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        x: i32,
        y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let n_in = rows_for_direction(state, "in").len();
        let n_out = rows_for_direction(state, "out").len();
        let log_cap = capitalize_first(&state.logging);

        let gap = px(12, scale);
        let card_w = (w - gap * 2) / 3;
        let pad = px(12, scale);
        let ic_box = px(34, scale);
        let ic_gap = px(10, scale);
        let ic_sz = px(20, scale);

        let cards: [(String, &str, &str, CplHit); 3] = [
            (
                n_in.to_string(),
                i18n::tr("Inbound Rules"),
                "inbound",
                CplHit::Nav("adv_in".into()),
            ),
            (
                n_out.to_string(),
                i18n::tr("Outbound Rules"),
                "outbound",
                CplHit::Nav("adv_out".into()),
            ),
            (
                if i18n::current_locale() == "en" {
                    format!("Logging: {log_cap}")
                } else {
                    log_cap
                },
                i18n::tr("Kernel Log Level"),
                "activity",
                CplHit::OpenFwProps,
            ),
        ];

        // Measure wrapped label height across all 3 KPI cards so long localized titles
        // (e.g. UK "Правила для вхідних підключень") wrap cleanly to 2 lines without clipping.
        let mut max_lbl_h = 0i32;
        for (i, (_, label, _, _)) in cards.iter().enumerate() {
            let cx = x + i as i32 * (card_w + gap);
            let cw = if i == 2 { x + w - cx } else { card_w };
            let tw = (cw - pad * 2 - ic_box - ic_gap).max(24);
            let lh = measure_wrapped_height(text, label, tw, 11.5, scale, FontRole::UiRegular);
            max_lbl_h = max_lbl_h.max(lh);
        }
        let card_h = px(74, scale).max(px(14, scale) + px(24, scale) + px(4, scale) + max_lbl_h + px(12, scale));

        if !UiRect::new(x, y, w, card_h).intersect(clip).is_empty() {
            for (i, (val, label, icon, hit)) in cards.iter().enumerate() {
                let cx = x + i as i32 * (card_w + gap);
                let cw = if i == 2 { x + w - cx } else { card_w };
                let r = UiRect::new(cx, y, cw, card_h);
                let hov = r.intersect(clip).contains(self.hover_x, self.hover_y);
                if hov {
                    draw_card_tinted_clipped(
                        surf,
                        r,
                        clip,
                        pal.tok.card2,
                        pal.tok.accent,
                        scale,
                        &pal.tok,
                    );
                } else {
                    draw_card_clipped(surf, r, clip, scale, &pal.tok);
                }
                let ic_r = UiRect::new(r.x + pad, r.y + (card_h - ic_box) / 2, ic_box, ic_box);
                let ic_rad = ModernTokens::radius_px(pal.tok.r_input, ic_box, ic_box, scale);
                fill_rounded_rect_clipped(surf, ic_r, ic_rad, clip, pal.tok.card2);
                icons.blit_clipped(
                    surf,
                    ic_r.x + (ic_box - ic_sz) / 2,
                    ic_r.y + (ic_box - ic_sz) / 2,
                    clip,
                    icon,
                    ic_sz as u32,
                    pal,
                );
                let tx = ic_r.right() + ic_gap;
                let tw = (r.right() - tx - pad).max(24);
                let val_px = if i == 2 { 14.5 } else { 18.0 };
                draw_text_elided_cy_clipped(
                    surf,
                    text,
                    tx,
                    r.y + px(14, scale),
                    px(24, scale),
                    tw,
                    r.intersect(clip),
                    val,
                    val_px,
                    scale,
                    FontRole::UiBold,
                    pal.tok.text,
                );
                draw_wrapped_clipped(
                    surf,
                    text,
                    tx,
                    r.y + px(40, scale),
                    tw,
                    r.intersect(clip),
                    label,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    false,
                );
                self.push_hit(r, clip, hit.clone(), CplCursor::Pointer);
            }
        }

        y + card_h + px(14, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_policy_summary_card<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        x: i32,
        y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let pad = px(16, scale);
        let btn_lbl = i18n::tr("Customize");
        let btn_w = button_width(text, btn_lbl, false, scale);
        let btn_h = px(28, scale);

        let avail = (w - pad * 2 - btn_w - px(16, scale)).max(160);
        let blk_lbl = i18n::tr("Block");
        let alw_lbl = i18n::tr("Allow");
        let seg_min_w = text.measure_width(blk_lbl, 11.0, scale, FontRole::UiBold)
            + text.measure_width(alw_lbl, 11.0, scale, FontRole::UiBold)
            + px(38, scale);
        let seg_w = px(136, scale).max(seg_min_w);
        let seg_h = px(26, scale);
        let in_block = state.defaults.incoming != "accept" || state.block_all.any();
        let out_allow = state.defaults.outgoing == "accept";

        let in_lbl = i18n::tr("Default Inbound");
        let out_lbl = i18n::tr("Default Outbound");
        let in_lbl_w = text.measure_width(in_lbl, 12.5, scale, FontRole::UiBold);
        let out_lbl_w = text.measure_width(out_lbl, 12.5, scale, FontRole::UiBold);
        let max_lbl_w = in_lbl_w.max(out_lbl_w);

        let col_w = (avail / 2).max(seg_w);
        let inline_lbl_w = col_w - seg_w - px(16, scale);
        let stacked = inline_lbl_w < max_lbl_w;
        let card_h = if stacked { px(82, scale) } else { px(66, scale) };
        let card_r = UiRect::new(x, y, w, card_h);
        if !card_r.intersect(clip).is_empty() {
            draw_card_clipped(surf, card_r, clip, scale, &pal.tok);

            let btn_r = UiRect::new(x + w - pad - btn_w, y + (card_h - btn_h) / 2, btn_w, btn_h);
            let bhov = btn_r.intersect(clip).contains(self.hover_x, self.hover_y);
            draw_button_clipped(
                surf, text, icons, btn_r, clip, btn_lbl, None, true, bhov, false, scale, pal,
            );
            self.push_hit(btn_r, clip, CplHit::Nav("onoff".into()), CplCursor::Pointer);

            let policies = [
                (in_lbl, in_block, !in_block),
                (out_lbl, !out_allow, out_allow),
            ];
            if stacked {
                // Stack each localized label cleanly above its [Block | Allow] toggle
                // so neither label ever truncates (e.g. UK "Типово для вхідних" / "Типово для вихідних").
                let col_gap = px(16, scale);
                let stack_col_w = ((avail - col_gap) / 2).max(seg_w);
                for (i, (lbl, is_block, is_allow)) in policies.iter().enumerate() {
                    let px_x = x + pad + i as i32 * (stack_col_w + col_gap);
                    let col_avail = (btn_r.x - px(8, scale) - px_x).min(stack_col_w);
                    if col_avail < seg_w.min(px(90, scale)) {
                        break;
                    }
                    draw_text_elided_cy_clipped(
                        surf,
                        text,
                        px_x,
                        y + px(12, scale),
                        px(20, scale),
                        col_avail,
                        card_r.intersect(clip),
                        lbl,
                        12.5,
                        scale,
                        FontRole::UiBold,
                        pal.tok.text,
                    );
                    let sr = UiRect::new(px_x, y + px(38, scale), seg_w.min(col_avail), seg_h);
                    draw_segmented_block_allow(surf, text, sr, clip, *is_block, *is_allow, scale, pal);
                }
            } else {
                for (i, (lbl, is_block, is_allow)) in policies.iter().enumerate() {
                    let px_x = x + pad + i as i32 * col_w;
                    let lbl_w = inline_lbl_w.max(50);
                    if px_x + seg_w > btn_r.x - px(8, scale) {
                        break;
                    }
                    draw_text_elided_cy_clipped(
                        surf,
                        text,
                        px_x,
                        y,
                        card_h,
                        lbl_w,
                        card_r.intersect(clip),
                        lbl,
                        12.5,
                        scale,
                        FontRole::UiBold,
                        pal.tok.text,
                    );
                    let sx = px_x
                        + text.measure_width(lbl, 12.5, scale, FontRole::UiBold).min(lbl_w)
                        + px(10, scale);
                    if sx + seg_w <= btn_r.x - px(8, scale) {
                        let sr = UiRect::new(sx, y + (card_h - seg_h) / 2, seg_w, seg_h);
                        draw_segmented_block_allow(surf, text, sr, clip, *is_block, *is_allow, scale, pal);
                    }
                }
            }
        }
        y + card_h + px(16, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_net_bar<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        settings: &Settings,
        net_info: &HashMap<String, NetInfo>,
        prof: &str,
        title: &str,
        x: i32,
        y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let on = state.is_live_active();
        let active: Vec<&crate::model::NetworkItem> = state
            .networks
            .iter()
            .filter(|n| {
                let cat = state
                    .categories
                    .get(&n.name)
                    .map(String::as_str)
                    .unwrap_or(n.category.as_str());
                cat == prof && n.state == "up"
            })
            .collect();
        let expanded = self.is_net_expanded(prof, state, !active.is_empty());
        let blocked = state.block_all.get(prof);

        let pad_x = px(14, scale);
        let pad_y = px(11, scale);
        let header_h = px(28, scale);
        let ic_sz = px(20, scale);
        let sub_text = if prof == "private" {
            i18n::tr("Home or work networks where you trust connected devices.")
        } else {
            i18n::tr("Public networks such as cafes or airports with stricter defaults.")
        };
        let fw_st_key = i18n::tr("Firewall state:");
        let inc_tr_key = i18n::tr("Incoming traffic:");
        let ntf_key = i18n::tr("Notifications:");
        let key_w_max = [fw_st_key, inc_tr_key, ntf_key]
            .iter()
            .map(|k| text.measure_width(k, 12.0, scale, FontRole::UiRegular))
            .max()
            .unwrap_or(0);
        let key_col_w = px(146, scale).max(key_w_max + px(12, scale)).min(px(230, scale));
        let indent = px(30, scale);
        let val_w = (w - pad_x * 2 - indent - key_col_w - px(14, scale)).max(80);
        let incoming_str = if blocked {
            i18n::tr("Block all incoming connections, including allowed apps")
        } else {
            i18n::tr("Block incoming connections not matching an allowed app or rule")
        };
        let notify_on = if prof == "private" {
            settings.notify_private
        } else {
            settings.notify_public
        };
        let notify_str = if notify_on {
            i18n::tr("Notify when NFUA Firewall blocks a new app")
        } else {
            i18n::tr("Do not notify when NFUA Firewall blocks a new app")
        };

        let details_h = if expanded {
            let sh = measure_wrapped_height(
                text,
                sub_text,
                w - pad_x * 2 - indent,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            let r1 = px(18, scale);
            let r2 = measure_wrapped_height(text, incoming_str, val_w, 12.0, scale, FontRole::UiRegular);
            let r3 = measure_wrapped_height(text, notify_str, val_w, 12.0, scale, FontRole::UiRegular);
            px(10, scale) + sh + px(8, scale) + r1 + px(6, scale) + r2 + px(6, scale) + r3 + px(6, scale)
        } else {
            0
        };
        let bar_h = pad_y * 2 + header_h + details_h;
        let bar_r = UiRect::new(x, y, w, bar_h);

        if !bar_r.intersect(clip).is_empty() {
            if on {
                draw_card_clipped(surf, bar_r, clip, scale, &pal.tok);
            } else {
                draw_card_tinted_clipped(
                    surf,
                    bar_r,
                    clip,
                    pal.cp_off_bar,
                    mix_rgb(pal.tok.border, pal.tok.warning, 0.35),
                    scale,
                    &pal.tok,
                );
            }

            let row_y = y + pad_y;
            let chev_w = px(28, scale);
            let chev_r = UiRect::new(x + w - pad_x - chev_w, row_y, chev_w, header_h);
            let chov = chev_r.intersect(clip).contains(self.hover_x, self.hover_y);
            if chov {
                let crad = pal.pill_radius(chev_r.w, chev_r.h, scale);
                fill_rounded_rect_clipped(surf, chev_r, crad, clip, pal.tok.hover);
            }
            draw_chevron_clipped(
                surf,
                chev_r,
                clip,
                expanded,
                scale,
                if chov { pal.tok.accent } else { pal.tok.muted },
            );
            self.push_hit(chev_r, clip, CplHit::NetExpand(prof.into()), CplCursor::Pointer);

            // Right-side status pill badge
            let (st_label, st_col) = if !on {
                (i18n::tr("Off"), pal.tok.warning)
            } else if blocked {
                (i18n::tr("Blocking All"), pal.tok.danger)
            } else {
                (i18n::tr("Protected"), pal.tok.success)
            };
            let st_w = text.measure_width(st_label, 11.0, scale, FontRole::UiBold) + px(18, scale);
            let st_h = px(22, scale);
            let st_x = chev_r.x - px(8, scale) - st_w;
            let st_r = UiRect::new(st_x, row_y + (header_h - st_h) / 2, st_w, st_h);
            draw_badge_pill_clipped(
                surf,
                text,
                st_r,
                clip,
                st_label,
                mix_rgb(pal.tok.card, st_col, if pal.is_light { 0.14 } else { 0.22 }),
                Some(mix_rgb(pal.tok.border, st_col, 0.55)),
                st_col,
                11.0,
                true,
                scale,
                pal.corner_style.is_rounded(),
            );

            let left_max_x = (st_x - px(10, scale)).max(x + pad_x + ic_sz + px(16, scale));
            let mut cx = x + pad_x;
            icons.blit_clipped(
                surf,
                cx,
                row_y + (header_h - ic_sz) / 2,
                clip,
                if on { "shield_on" } else { "shield_amber" },
                ic_sz as u32,
                pal,
            );
            cx += ic_sz + px(10, scale);
            let title_clip = UiRect::new(cx, row_y, (left_max_x - cx).max(0), header_h).intersect(clip);
            let tw = draw_text_centered_y_clipped(
                surf, text, cx, row_y, header_h, title_clip, title, 13.0, scale,
                FontRole::UiBold, pal.cp_text,
            );
            cx += tw + px(12, scale);

            if cx < left_max_x {
                if active.is_empty() {
                    let nc_clip = UiRect::new(cx, row_y, (left_max_x - cx).max(0), header_h).intersect(clip);
                    draw_text_elided_cy_clipped(
                        surf, text, cx, row_y, header_h, (left_max_x - cx).max(0), nc_clip,
                        i18n::tr("Not connected"), 12.0, scale, FontRole::UiRegular, pal.cp_dim,
                    );
                } else {
                    for n in &active {
                        let avail = left_max_x - cx;
                        if avail <= px(30, scale) {
                            break;
                        }
                        let net_desc = net_info
                            .get(&n.name)
                            .filter(|i| !i.networks.is_empty())
                            .map(|i| i.networks.join(", "))
                            .unwrap_or_else(|| n.state.clone());
                        let link_str = format!("{} ({})", n.name, net_desc);
                        let lw = (text.measure_width(&link_str, 11.5, scale, FontRole::UiRegular)
                            + px(16, scale))
                        .min(avail);
                        let lh = px(22, scale);
                        let lr = UiRect::new(cx, row_y + (header_h - lh) / 2, lw, lh);
                        let lhov = lr.intersect(clip).contains(self.hover_x, self.hover_y);
                        draw_badge_pill_clipped(
                            surf,
                            text,
                            lr,
                            clip,
                            &link_str,
                            if lhov { pal.tok.hover } else { pal.tok.card2 },
                            Some(if lhov { pal.tok.accent } else { pal.tok.border }),
                            if lhov { pal.tok.text } else { pal.tok.accent },
                            11.5,
                            false,
                            scale,
                            pal.corner_style.is_rounded(),
                        );
                        self.push_hit(lr, clip, CplHit::NetLink(n.name.clone()), CplCursor::Pointer);
                        cx += lw + px(8, scale);
                    }
                }
            }

            if expanded {
                let line_t = px(1, scale).max(1);
                let div_y = row_y + header_h + px(6, scale);
                fill_rect_clipped(
                    surf,
                    UiRect::new(x + pad_x, div_y, (w - pad_x * 2).max(0), line_t),
                    clip,
                    pal.tok.border,
                );
                let mut dy = div_y + px(8, scale);
                let dx = x + pad_x + indent;
                let sh = draw_wrapped_clipped(
                    surf, text, dx, dy, w - pad_x * 2 - indent, clip, sub_text, 12.0, scale,
                    FontRole::UiRegular, pal.cp_dim, false,
                );
                dy += sh + px(8, scale);
                let rows_kv = [
                    (
                        fw_st_key,
                        if on {
                            i18n::tr("Active (On)")
                        } else {
                            i18n::tr("Off (Manual)")
                        },
                    ),
                    (inc_tr_key, incoming_str),
                    (ntf_key, notify_str),
                ];
                for (k, v) in rows_kv {
                    let k_clip = UiRect::new(dx, dy, key_col_w, px(24, scale)).intersect(clip);
                    draw_text_top_clipped(
                        surf, text, dx, dy, k_clip, k, 12.0, scale, FontRole::UiRegular, pal.cp_dim,
                    );
                    let vh = draw_wrapped_clipped(
                        surf, text, dx + key_col_w + px(12, scale), dy, val_w, clip, v, 12.0,
                        scale, FontRole::UiRegular, pal.cp_text, false,
                    );
                    dy += vh + px(6, scale);
                }
            }
        }

        y + bar_h + px(10, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_apps<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        gate: Option<&str>,
        read_error: Option<&str>,
        x: i32,
        mut y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        y = self.draw_page_header(
            surf,
            text,
            icons,
            i18n::tr("Allowed Apps"),
            x,
            y,
            w,
            clip,
            scale,
            pal,
        );

        // Subtitle + Unlock / Editing state pill
        let cs_lbl = if self.editing {
            i18n::tr("Editing Unlocked")
        } else {
            i18n::tr("Unlock Changes")
        };
        let cs_w = button_width(text, cs_lbl, !self.editing, scale);
        let cs_h = px(30, scale);
        let sub_w = (w - cs_w - px(14, scale)).max(80);
        let sub_h = draw_wrapped_clipped(
            surf, text, x, y + px(2, scale), sub_w, clip,
            i18n::tr("Choose which apps and network ports can accept incoming connections on Private or Public networks."),
            12.0, scale, FontRole::UiRegular, pal.cp_dim, false,
        );
        let cs_r = UiRect::new(x + w - cs_w, y, cs_w, cs_h);
        if self.editing {
            draw_badge_pill_clipped(
                surf,
                text,
                cs_r,
                clip,
                cs_lbl,
                mix_rgb(pal.tok.card, pal.tok.success, if pal.is_light { 0.14 } else { 0.22 }),
                Some(mix_rgb(pal.tok.border, pal.tok.success, 0.55)),
                pal.tok.success,
                11.5,
                true,
                scale,
                pal.corner_style.is_rounded(),
            );
        } else {
            let cs_en = gate.is_none();
            let cs_hov = cs_en && cs_r.intersect(clip).contains(self.hover_x, self.hover_y);
            draw_button_clipped(
                surf, text, icons, cs_r, clip, cs_lbl, Some("shield_uac"), cs_en, cs_hov, true, scale, pal,
            );
            if cs_en {
                self.push_hit(cs_r, clip, CplHit::ChangeSettings, CplCursor::Pointer);
            }
        }
        y += sub_h.max(cs_h) + px(6, scale);

        // Risks link
        let risks_txt = i18n::tr("What are the risks of allowing an app through the firewall?");
        let rw = text.measure_width(risks_txt, 11.5, scale, FontRole::UiRegular);
        let rh = measure_wrapped_height(text, risks_txt, w, 11.5, scale, FontRole::UiRegular);
        let rr = UiRect::new(x, y, rw.min(w), rh);
        let rhov = rr.intersect(clip).contains(self.hover_x, self.hover_y);
        draw_wrapped_clipped(
            surf, text, x, y, w, clip, risks_txt, 11.5, scale, FontRole::UiRegular,
            if rhov { pal.link_hover } else { pal.link }, rhov,
        );
        self.push_hit(rr, clip, CplHit::RisksLink, CplCursor::Pointer);
        y += rh + px(4, scale);

        // Outgoing access per app lives in the Advanced window (App Guard).
        let ag_txt = crate::tr_tpl("Control app internet access\u{2026}", "Керувати доступом програм до інтернету\u{2026}");
        let aw = text.measure_width(ag_txt, 11.5, scale, FontRole::UiRegular);
        let ah = measure_wrapped_height(text, ag_txt, w, 11.5, scale, FontRole::UiRegular);
        let ar = UiRect::new(x, y, aw.min(w), ah);
        let ahov = ar.intersect(clip).contains(self.hover_x, self.hover_y);
        draw_wrapped_clipped(
            surf, text, x, y, w, clip, ag_txt, 11.5, scale, FontRole::UiRegular,
            if ahov { pal.link_hover } else { pal.link }, ahov,
        );
        self.push_hit(ar, clip, CplHit::Nav("adv_apps".into()), CplCursor::Pointer);
        y += ah + px(10, scale);

        y = self.draw_note_box(surf, text, icons, state, gate, read_error, x, y, w, clip, scale, pal);

        // Top Search & Filter Toolbar (10 lpx search input + filter pills + "+ Allow App" pill)
        let bar_h = px(32, scale);
        let add_lbl = i18n::tr("+ Allow App");
        let add_w = button_width(text, add_lbl, false, scale);
        let add_r = UiRect::new(x + w - add_w, y, add_w, bar_h);
        let add_hov = self.editing && add_r.intersect(clip).contains(self.hover_x, self.hover_y);
        draw_button_clipped(
            surf, text, icons, add_r, clip, add_lbl, None, self.editing, add_hov, true, scale, pal,
        );
        if self.editing {
            self.push_hit(add_r, clip, CplHit::AllowAnother, CplCursor::Pointer);
        }

        let search_w = ((w - add_w - px(16, scale)) * 44 / 100).clamp(px(140, scale), px(250, scale));
        let search_r = UiRect::new(x, y, search_w, bar_h);
        let clear_r = draw_search_box_clipped(
            surf,
            text,
            icons,
            search_r,
            clip,
            &self.apps_search,
            i18n::tr("Filter apps or ports..."),
            self.apps_search_focused,
            self.hover_x,
            self.hover_y,
            scale,
            pal,
        );
        self.push_hit(search_r, clip, CplHit::AppsSearchBox, CplCursor::Text);
        if let Some(cr) = clear_r {
            self.push_hit(cr, clip, CplHit::AppsSearchClear, CplCursor::Pointer);
        }

        // Filter chips (All | Allowed | Private | Public)
        let mut fx = search_r.right() + px(10, scale);
        let chip_h = px(28, scale);
        let chip_y = y + (bar_h - chip_h) / 2;
        let pub_lbl = if i18n::current_locale() == "en" {
            "Public"
        } else {
            i18n::tr("Public Network")
        };
        let filters = [
            (AppsFilter::All, i18n::tr("All")),
            (AppsFilter::Allowed, i18n::tr("Allowed")),
            (AppsFilter::Private, i18n::tr("Private")),
            (AppsFilter::Public, pub_lbl),
        ];
        for (filt, flbl) in filters {
            let cw = text.measure_width(flbl, 11.5, scale, FontRole::UiBold) + px(20, scale);
            if fx + cw > add_r.x - px(8, scale) {
                break;
            }
            let fr = UiRect::new(fx, chip_y, cw, chip_h);
            let active = self.apps_filter == filt;
            let fhov = fr.intersect(clip).contains(self.hover_x, self.hover_y);
            let (bg, bcol, fg) = if active {
                (pal.tok.accent, Some(pal.tok.accent), pal.tok.accent_ink)
            } else if fhov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (pal.tok.card2, Some(pal.tok.border), pal.tok.muted)
            };
            draw_badge_pill_clipped(
                surf,
                text,
                fr,
                clip,
                flbl,
                bg,
                bcol,
                fg,
                11.5,
                active,
                scale,
                pal.corner_style.is_rounded(),
            );
            self.push_hit(fr, clip, CplHit::AppsFilterChip(filt), CplCursor::Pointer);
            fx += cw + px(6, scale);
        }
        y += bar_h + px(12, scale);

        // Allowed Apps Card-Wrapped Table — strictly computed with `TableGeom`
        let line_t = px(1, scale).max(1);
        let hdr_h = px(30, scale);
        let row_h = px(34, scale);
        let card_pad_v = px(6, scale);
        let card_pad_h = px(2, scale);
        let table_h = hdr_h + 9 * row_h + 2 * line_t;
        let card_h = table_h + card_pad_v * 2;
        let card_r = UiRect::new(x, y, w, card_h);
        draw_card_clipped(surf, card_r, clip, scale, &pal.tok);

        let sb_w = px(14, scale);
        let table_r = UiRect::new(x + card_pad_h, y + card_pad_v, (w - card_pad_h * 2).max(20), table_h);

        let q_low = self.apps_search.trim().to_lowercase();
        let rows: Vec<AllowedAppRow> = allowed_apps(state)
            .into_iter()
            .filter(|a| {
                let (pv, pb) = self.edits.get(&a.key).copied().unwrap_or((a.private, a.public));
                let match_filter = match self.apps_filter {
                    AppsFilter::All => true,
                    AppsFilter::Allowed => pv || pb,
                    AppsFilter::Private => pv,
                    AppsFilter::Public => pb,
                };
                if !match_filter {
                    return false;
                }
                q_low.is_empty() || app_matches_query(a, &q_low)
            })
            .collect();

        let total_h = (rows.len() as i32) * row_h;
        let prelim_body_h = (table_h - hdr_h - line_t).max(0);
        let has_vscroll = total_h > prelim_body_h;
        let vscroll_w = if has_vscroll { sb_w } else { 0 };
        let geom = TableGeom::compute(table_r, hdr_h, 0, line_t, vscroll_w, 0);
        self.apps_table_rect = geom.outer.intersect(clip);
        self.apps_table_geom = geom;
        self.apps_content_h = total_h;
        self.apps_max_scroll_y = (total_h - geom.body.h).max(0);
        if self.apps_scroll_y > self.apps_max_scroll_y {
            self.apps_scroll_y = self.apps_max_scroll_y;
        }

        fill_rect_clipped(surf, geom.inner, clip, pal.tok.card);

        let hdr_app = i18n::tr("App or Feature");
        let hdr_act = i18n::tr("Action");
        let hdr_priv = i18n::tr("Private");
        let hdr_pub = pub_lbl;
        let act_allow = i18n::tr("Allow");
        let act_deny = i18n::tr("Deny");
        let col_pub_w = px(74, scale)
            .max(text.measure_width(hdr_pub, 11.5, scale, FontRole::UiBold) + px(16, scale))
            .min(geom.body.w / 4);
        let col_priv_w = px(74, scale)
            .max(text.measure_width(hdr_priv, 11.5, scale, FontRole::UiBold) + px(16, scale))
            .min(geom.body.w / 4);
        let col_act_w = px(82, scale)
            .max(
                text.measure_width(hdr_act, 11.5, scale, FontRole::UiBold)
                    .max(text.measure_width(act_allow, 10.5, scale, FontRole::UiBold))
                    .max(text.measure_width(act_deny, 10.5, scale, FontRole::UiBold))
                    + px(22, scale),
            )
            .min(geom.body.w / 4);
        let col_name_w = (geom.body.w - col_act_w - col_priv_w - col_pub_w).max(0);
        let col0_x = geom.body.x;
        let col_act_x = col0_x + col_name_w;
        let col1_x = col_act_x + col_act_w;
        let col2_x = col1_x + col_priv_w;

        // Column headers
        let hdr_clip = geom.header.intersect(clip);
        fill_rect_clipped(surf, geom.header, hdr_clip, pal.tok.card2);
        fill_rect_clipped(
            surf,
            UiRect::new(geom.inner.x, geom.header_sep_y, geom.inner.w, line_t),
            clip,
            pal.tok.border,
        );
        let pad_cell = px(10, scale);
        draw_text_elided_cy_clipped(
            surf, text, col0_x + pad_cell, geom.header.y, geom.header.h,
            (col_name_w - pad_cell * 2).max(0),
            UiRect::new(col0_x, geom.header.y, col_name_w, geom.header.h).intersect(hdr_clip),
            hdr_app, 11.5, scale, FontRole::UiBold, pal.tok.muted,
        );
        for (cx_col, cw_col, clbl) in [
            (col_act_x, col_act_w, hdr_act),
            (col1_x, col_priv_w, hdr_priv),
            (col2_x, col_pub_w, hdr_pub),
        ] {
            let tw = text.measure_width(clbl, 11.5, scale, FontRole::UiBold);
            draw_text_elided_cy_clipped(
                surf, text, cx_col + ((cw_col - tw) / 2).max(4), geom.header.y, geom.header.h,
                (cw_col - 8).max(0),
                UiRect::new(cx_col, geom.header.y, cw_col, geom.header.h).intersect(hdr_clip),
                clbl, 11.5, scale, FontRole::UiBold, pal.tok.muted,
            );
        }

        // Data rows — strictly clipped to `body_clip`
        let body_clip = geom.body.intersect(clip);
        let ic_sz = px(16, scale);
        let cb_sz = px(16, scale);
        if state.rules.is_none() && rows.is_empty() {
            draw_text_elided_cy_clipped(
                surf, text, col0_x + pad_cell, geom.body.y + px(8, scale), row_h,
                (geom.body.w - pad_cell * 2).max(0), body_clip,
                i18n::tr("Rules require the NFUA Firewall service."),
                12.0, scale, FontRole::UiRegular, pal.tok.muted,
            );
        } else if rows.is_empty() {
            draw_text_elided_cy_clipped(
                surf, text, col0_x + pad_cell, geom.body.y + px(8, scale), row_h,
                (geom.body.w - pad_cell * 2).max(0), body_clip,
                i18n::tr("No matching apps or features."),
                12.0, scale, FontRole::UiRegular, pal.tok.muted,
            );
        }
        for (i, a) in rows.iter().enumerate() {
            let ry = geom.body.y + (i as i32) * row_h - self.apps_scroll_y;
            if ry + row_h <= body_clip.y || ry >= body_clip.bottom() {
                continue;
            }
            let row_r = UiRect::new(geom.body.x, ry, geom.body.w, row_h);
            let row_vis = row_r.intersect(body_clip);
            if row_vis.is_empty() {
                continue;
            }
            let sel = self.selected_app_key.as_deref() == Some(a.key.as_str());
            let hov = row_vis.contains(self.hover_x, self.hover_y);
            if sel {
                fill_rect_clipped(surf, row_r, body_clip, pal.tok.accent_soft);
                fill_rect_clipped(
                    surf,
                    UiRect::new(row_r.x, ry, px(3, scale).max(2), row_h),
                    body_clip,
                    pal.tok.accent,
                );
            } else if hov {
                fill_rect_clipped(surf, row_r, body_clip, pal.tok.hover);
            } else if i % 2 == 1 {
                fill_rect_clipped(
                    surf,
                    row_r,
                    body_clip,
                    mix_rgb(pal.tok.card, pal.tok.card2, 0.45),
                );
            }
            fill_rect_clipped(
                surf,
                UiRect::new(row_r.x, ry + row_h - line_t, row_r.w, line_t),
                body_clip,
                mix_rgb(pal.tok.card, pal.tok.border, 0.45),
            );

            let name_cell_clip = UiRect::new(col0_x, ry, col_name_w, row_h).intersect(body_clip);
            let ic_name = if a.key.starts_with("rule:") { "program" } else { "wall" };
            icons.blit_clipped(
                surf,
                col0_x + pad_cell,
                ry + (row_h - ic_sz) / 2,
                name_cell_clip,
                ic_name,
                ic_sz as u32,
                pal,
            );
            let name_tx = col0_x + pad_cell + ic_sz + px(9, scale);
            let port_badge = if !a.ports.is_empty() {
                Some(short_port_badge(&a.ports))
            } else {
                None
            };
            let port_pill_w = port_badge
                .as_ref()
                .map(|p| (text.measure_width(p, 10.5, scale, FontRole::Mono) + px(14, scale)).min(col_name_w / 3))
                .unwrap_or(0);
            let name_avail = (col_act_x - name_tx - pad_cell - if port_pill_w > 0 { port_pill_w + px(8, scale) } else { 0 }).max(24);
            let name_disp = i18n::tr_dyn(&a.name);
            draw_text_elided_cy_clipped(
                surf, text, name_tx, ry, row_h, name_avail, name_cell_clip,
                &name_disp, 12.5, scale,
                if sel { FontRole::UiBold } else { FontRole::UiRegular },
                pal.tok.text,
            );
            if let Some(pstr) = port_badge {
                if port_pill_w > px(24, scale) {
                    let ph = px(20, scale);
                    let pr = UiRect::new(col_act_x - pad_cell - port_pill_w, ry + (row_h - ph) / 2, port_pill_w, ph);
                    draw_badge_pill_clipped(
                        surf,
                        text,
                        pr,
                        name_cell_clip,
                        &pstr,
                        pal.tok.card2,
                        Some(pal.tok.border),
                        pal.tok.muted,
                        10.5,
                        false,
                        scale,
                        pal.corner_style.is_rounded(),
                    );
                }
            }

            let (pv, pb) = self.edits.get(&a.key).copied().unwrap_or((a.private, a.public));
            let is_allowed = pv || pb;
            let (act_lbl, act_col) = if is_allowed {
                (act_allow, pal.tok.success)
            } else {
                (act_deny, pal.tok.danger)
            };
            let act_clip = UiRect::new(col_act_x, ry, col_act_w, row_h).intersect(body_clip);
            let act_bw = (text.measure_width(act_lbl, 10.5, scale, FontRole::UiBold) + px(16, scale))
                .min((col_act_w - px(8, scale)).max(24));
            let act_bh = px(20, scale);
            let act_br = UiRect::new(
                col_act_x + (col_act_w - act_bw) / 2,
                ry + (row_h - act_bh) / 2,
                act_bw,
                act_bh,
            );
            draw_badge_pill_clipped(
                surf,
                text,
                act_br,
                act_clip,
                act_lbl,
                mix_rgb(pal.tok.card, act_col, if pal.is_light { 0.14 } else { 0.22 }),
                Some(mix_rgb(pal.tok.border, act_col, 0.55)),
                act_col,
                10.5,
                true,
                scale,
                pal.corner_style.is_rounded(),
            );

            let priv_clip = UiRect::new(col1_x, ry, col_priv_w, row_h).intersect(body_clip);
            let pub_clip = UiRect::new(col2_x, ry, col_pub_w, row_h).intersect(body_clip);
            let cb1_x = col1_x + (col_priv_w - cb_sz) / 2;
            let cb2_x = col2_x + (col_pub_w - cb_sz) / 2;
            let cb_y = ry + (row_h - cb_sz) / 2;
            draw_checkbox_clipped(surf, cb1_x, cb_y, cb_sz, priv_clip, pv, self.editing, pal);
            draw_checkbox_clipped(surf, cb2_x, cb_y, cb_sz, pub_clip, pb, self.editing, pal);
            self.push_hit(row_r, body_clip, CplHit::AppRow(a.key.clone()), CplCursor::Arrow);
            if self.editing {
                self.push_hit(
                    UiRect::new(col1_x, ry, col_priv_w, row_h),
                    body_clip,
                    CplHit::AppCheck(a.key.clone(), true),
                    CplCursor::Pointer,
                );
                self.push_hit(
                    UiRect::new(col2_x, ry, col_pub_w, row_h),
                    body_clip,
                    CplHit::AppCheck(a.key.clone(), false),
                    CplCursor::Pointer,
                );
            }
        }
        if has_vscroll {
            let vis_track = geom.vscroll.intersect(clip);
            let min_thumb = (geom.vscroll.w * 2).max(24).min(geom.vscroll.h);
            let min_hit_w = (14.0 * scale).round() as i32;
            self.apps_vscroll = if !vis_track.is_empty() {
                VScrollbar::compute(
                    geom.vscroll.x, geom.vscroll.y, geom.vscroll.w, geom.vscroll.h,
                    geom.body.h, total_h, self.apps_scroll_y, min_thumb, min_hit_w,
                )
            } else {
                None
            };
            let hov = self.apps_vscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(CplDrag::TableScroll { .. }));
            self.apps_vscroll_thumb = draw_vscrollbar_clipped(
                surf, geom.vscroll, clip, total_h, geom.body.h, self.apps_scroll_y, hov, pal,
            );
        }

        y += card_h + px(14, scale);

        // Bottom Action Strip: Left (Details, Remove) | Right (Cancel, Save Changes)
        let det_lbl = i18n::tr("Details...");
        let rem_lbl = i18n::tr("Remove");
        let cancel_lbl = i18n::tr("Cancel");
        let btn_h = px(30, scale);
        let det_w = button_width(text, det_lbl, false, scale);
        let rem_w = button_width(text, rem_lbl, false, scale);
        let det_r = UiRect::new(x, y, det_w, btn_h);
        let rem_r = UiRect::new(det_r.right() + px(8, scale), y, rem_w, btn_h);
        let has_sel = self.selected_app_key.is_some();

        draw_button_clipped(
            surf, text, icons, det_r, clip, det_lbl, None, has_sel,
            has_sel && det_r.intersect(clip).contains(self.hover_x, self.hover_y),
            false, scale, pal,
        );
        draw_danger_button_clipped(
            surf, text, icons, rem_r, clip, rem_lbl, None, self.editing && has_sel,
            self.editing && has_sel && rem_r.intersect(clip).contains(self.hover_x, self.hover_y),
            scale, pal,
        );
        if has_sel {
            self.push_hit(det_r, clip, CplHit::AppDetails, CplCursor::Pointer);
        }
        if self.editing && has_sel {
            self.push_hit(rem_r, clip, CplHit::AppRemove, CplCursor::Pointer);
        }

        let cancel_w = button_width(text, cancel_lbl, false, scale);
        let ok_lbl = if self.edits.is_empty() {
            i18n::tr("Done")
        } else {
            i18n::tr("Save Changes")
        };
        let ok_w = button_width(text, ok_lbl, false, scale);
        let cancel_r = UiRect::new(x + w - cancel_w, y, cancel_w, btn_h);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ok_w, y, ok_w, btn_h);
        draw_button_clipped(
            surf, text, icons, ok_r, clip, ok_lbl, None, true,
            ok_r.intersect(clip).contains(self.hover_x, self.hover_y), true, scale, pal,
        );
        draw_button_clipped(
            surf, text, icons, cancel_r, clip, cancel_lbl, None, true,
            cancel_r.intersect(clip).contains(self.hover_x, self.hover_y), false, scale, pal,
        );
        self.push_hit(ok_r, clip, CplHit::AppsOk, CplCursor::Pointer);
        self.push_hit(cancel_r, clip, CplHit::AppsCancel, CplCursor::Pointer);

        y + btn_h + px(12, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_onoff<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        gate: Option<&str>,
        read_error: Option<&str>,
        x: i32,
        mut y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let draft = self.onoff_draft.clone().unwrap_or(OnOffDraft {
            on: false,
            block_private: false,
            block_public: false,
            notify_private: true,
            notify_public: true,
        });

        y = self.draw_page_header(
            surf,
            text,
            icons,
            i18n::tr("Policies & Alerts"),
            x,
            y,
            w,
            clip,
            scale,
            pal,
        );
        let sh = draw_wrapped_clipped(
            surf, text, x, y, w, clip,
            i18n::tr("Configure firewall enforcement, strict incoming blocking, and blocked-app notifications for each network type."),
            12.0, scale, FontRole::UiRegular, pal.cp_dim, false,
        );
        y += sh + px(12, scale);

        let dummy = FirewallState::default();
        y = self.draw_note_box(surf, text, icons, &dummy, gate, read_error, x, y, w, clip, scale, pal);

        let ic_sz = px(22, scale);
        let ctl_sz = px(16, scale);
        let pad = px(16, scale);
        let pub_settings_title = if i18n::current_locale() == "en" {
            "Public Network Settings"
        } else {
            i18n::tr("Public Network")
        };
        for &(prof, title) in &[
            ("private", i18n::tr("Private Network Settings")),
            ("public", pub_settings_title),
        ] {
            let blk = if prof == "private" { draft.block_private } else { draft.block_public };
            let ntf = if prof == "private" { draft.notify_private } else { draft.notify_public };

            let gx = x + pad;
            let rx = gx + ic_sz + px(12, scale);
            let r_txt_x = rx + ctl_sz + px(8, scale);
            let r_txt_w = (x + w - pad - r_txt_x).max(60);
            let cx = rx + px(24, scale);
            let c_txt_x = cx + ctl_sz + px(8, scale);
            let c_txt_w = (x + w - pad - c_txt_x).max(60);
            let min_row_h = px(22, scale);

            let on_txt = i18n::tr("Turn on NFUA Firewall");
            let on_h = measure_wrapped_height(text, on_txt, r_txt_w, 12.5, scale, FontRole::UiBold).max(ic_sz);
            let blk_txt = i18n::tr("Block all incoming connections, including apps in the allowed list");
            let blk_h = measure_wrapped_height(text, blk_txt, c_txt_w, 12.0, scale, FontRole::UiRegular).max(min_row_h);
            let ntf_txt = i18n::tr("Notify me when NFUA Firewall blocks a new app");
            let ntf_h = measure_wrapped_height(text, ntf_txt, c_txt_w, 12.0, scale, FontRole::UiRegular).max(min_row_h);
            let off_txt = i18n::tr("Turn off NFUA Firewall (manual mode)");
            let off_h = measure_wrapped_height(text, off_txt, r_txt_w, 12.5, scale, FontRole::UiRegular).max(ic_sz);

            let card_h = pad + px(22, scale) + px(10, scale) + on_h + px(8, scale) + blk_h + px(6, scale) + ntf_h + px(10, scale) + off_h + pad;
            let card_r = UiRect::new(x, y, w, card_h);

            if !card_r.intersect(clip).is_empty() {
                draw_card_clipped(surf, card_r, clip, scale, &pal.tok);
                let mut cy = y + pad;
                draw_text_top_clipped(
                    surf, text, gx, cy, UiRect::new(gx, cy, w - pad * 2, px(22, scale)).intersect(clip),
                    title, 13.5, scale, FontRole::UiBold, pal.tok.text,
                );
                cy += px(22, scale) + px(10, scale);

                // Turn on radio
                icons.blit_clipped(surf, gx, cy, clip, "shield_on", ic_sz as u32, pal);
                let r_on_r = UiRect::new(rx, cy, (x + w - pad - rx).max(0), on_h);
                draw_radio_clipped(surf, rx, cy + (ic_sz - ctl_sz) / 2, ctl_sz, clip, draft.on, true, pal);
                draw_wrapped_clipped(
                    surf, text, r_txt_x, cy + px(2, scale), r_txt_w, clip,
                    on_txt, 12.5, scale, FontRole::UiBold, pal.tok.text, false,
                );
                self.push_hit(r_on_r, clip, CplHit::OnOffRadio(true), CplCursor::Pointer);
                cy += on_h + px(8, scale);

                // Indented checkboxes
                let blk_r = UiRect::new(cx, cy, (x + w - pad - cx).max(0), blk_h);
                draw_checkbox_clipped(surf, cx, cy + (min_row_h - ctl_sz) / 2, ctl_sz, clip, blk, draft.on, pal);
                draw_wrapped_clipped(
                    surf, text, c_txt_x, cy + px(2, scale), c_txt_w, clip, blk_txt,
                    12.0, scale, FontRole::UiRegular,
                    if draft.on { pal.tok.text } else { pal.disabled_text }, false,
                );
                if draft.on {
                    self.push_hit(blk_r, clip, CplHit::OnOffBlock(prof.into()), CplCursor::Pointer);
                }
                cy += blk_h + px(6, scale);

                let ntf_r = UiRect::new(cx, cy, (x + w - pad - cx).max(0), ntf_h);
                draw_checkbox_clipped(surf, cx, cy + (min_row_h - ctl_sz) / 2, ctl_sz, clip, ntf, draft.on, pal);
                draw_wrapped_clipped(
                    surf, text, c_txt_x, cy + px(2, scale), c_txt_w, clip, ntf_txt,
                    12.0, scale, FontRole::UiRegular,
                    if draft.on { pal.tok.text } else { pal.disabled_text }, false,
                );
                if draft.on {
                    self.push_hit(ntf_r, clip, CplHit::OnOffNotify(prof.into()), CplCursor::Pointer);
                }
                cy += ntf_h + px(10, scale);

                // Turn off radio
                icons.blit_clipped(surf, gx, cy, clip, "shield_amber", ic_sz as u32, pal);
                let r_off_r = UiRect::new(rx, cy, (x + w - pad - rx).max(0), off_h);
                draw_radio_clipped(surf, rx, cy + (ic_sz - ctl_sz) / 2, ctl_sz, clip, !draft.on, true, pal);
                draw_wrapped_clipped(
                    surf, text, r_txt_x, cy + px(2, scale), r_txt_w, clip, off_txt,
                    12.5, scale, FontRole::UiRegular, pal.tok.text, false,
                );
                self.push_hit(r_off_r, clip, CplHit::OnOffRadio(false), CplCursor::Pointer);
            }
            y += card_h + px(12, scale);
        }

        let dim_h = draw_wrapped_clipped(
            surf, text, x, y, w, clip,
            crate::tr_tpl(
                "NFUA Firewall has one switch for both network profiles: turning it on or off here applies to both. Notification preferences are saved locally.",
                "Брандмауер NFUA має один перемикач для обох мережевих профілів: увімкнення або вимкнення тут діє на обидва. Параметри сповіщень зберігаються локально.",
            ),
            11.5, scale, FontRole::UiRegular, pal.cp_dim, false,
        );
        y += dim_h + px(16, scale);

        let btn_h = px(30, scale);
        let cancel_lbl = i18n::tr("Cancel");
        let ok_lbl = i18n::tr("Save Changes");
        let cancel_w = button_width(text, cancel_lbl, false, scale);
        let ok_w = button_width(text, ok_lbl, true, scale);
        let cancel_r = UiRect::new(x + w - cancel_w, y, cancel_w, btn_h);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ok_w, y, ok_w, btn_h);
        let ok_en = gate.is_none();
        draw_button_clipped(
            surf, text, icons, ok_r, clip, ok_lbl, Some("shield_uac"), ok_en,
            ok_en && ok_r.intersect(clip).contains(self.hover_x, self.hover_y), true, scale, pal,
        );
        draw_button_clipped(
            surf, text, icons, cancel_r, clip, cancel_lbl, None, true,
            cancel_r.intersect(clip).contains(self.hover_x, self.hover_y), false, scale, pal,
        );
        if ok_en {
            self.push_hit(ok_r, clip, CplHit::OnOffOk, CplCursor::Pointer);
        }
        self.push_hit(cancel_r, clip, CplHit::OnOffCancel, CplCursor::Pointer);
        y + btn_h + px(12, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_defaults<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        gate: Option<&str>,
        read_error: Option<&str>,
        x: i32,
        mut y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        y = self.draw_page_header(
            surf,
            text,
            icons,
            i18n::tr("Restore Default Settings"),
            x,
            y,
            w,
            clip,
            scale,
            pal,
        );

        let dummy = FirewallState::default();
        y = self.draw_note_box(surf, text, icons, &dummy, gate, read_error, x, y, w, clip, scale, pal);

        let pad = px(18, scale);
        let ic_sz = px(28, scale);
        let tx = x + pad + ic_sz + px(14, scale);
        let tw = (w - (tx - x) - pad).max(80);
        let t1 = i18n::tr("Restoring defaults removes all custom NFUA Firewall rules across every network profile. Some apps may stop accepting incoming connections until re-allowed.");
        let t2 = if i18n::current_locale() == "en" {
            format!(
                "An export of your current rules is saved first in {STATE_DIR}/backups, the default policies return to block inbound and allow outbound, and the firewall is turned OFF."
            )
        } else {
            format!(
                "{} {STATE_DIR}/backups · {}, {} · {}",
                crate::tr_tpl("Rules are exported first to", "Спершу правила буде експортовано до"),
                i18n::tr("Block inbound"),
                i18n::tr("Allow outbound"),
                i18n::tr("Firewall Off")
            )
        };
        let h1 = measure_wrapped_height(text, t1, tw, 12.5, scale, FontRole::UiBold);
        let h2 = measure_wrapped_height(text, &t2, tw, 12.0, scale, FontRole::UiRegular);
        let card_h = pad + h1 + px(10, scale) + h2 + pad;
        let card_r = UiRect::new(x, y, w, card_h);
        if !card_r.intersect(clip).is_empty() {
            draw_card_tinted_clipped(
                surf,
                card_r,
                clip,
                pal.cp_warn_bg,
                pal.cp_warn_line,
                scale,
                &pal.tok,
            );
            icons.blit_clipped(surf, x + pad, y + pad, clip, "warning", ic_sz as u32, pal);
            let mut cy = y + pad;
            cy += draw_wrapped_clipped(
                surf, text, tx, cy, tw, clip, t1, 12.5, scale, FontRole::UiBold, pal.tok.text, false,
            ) + px(10, scale);
            draw_wrapped_clipped(
                surf, text, tx, cy, tw, clip, &t2, 12.0, scale, FontRole::UiRegular, pal.tok.muted, false,
            );
        }
        y += card_h + px(18, scale);

        let btn_h = px(30, scale);
        let cancel_lbl = i18n::tr("Cancel");
        let res_lbl = i18n::tr("Restore Defaults");
        let cancel_w = button_width(text, cancel_lbl, false, scale);
        let res_w = button_width(text, res_lbl, true, scale);
        let cancel_r = UiRect::new(x + w - cancel_w, y, cancel_w, btn_h);
        let res_r = UiRect::new(cancel_r.x - px(8, scale) - res_w, y, res_w, btn_h);
        let en = gate.is_none();
        draw_danger_button_clipped(
            surf, text, icons, res_r, clip, res_lbl, Some("shield_uac"), en,
            en && res_r.intersect(clip).contains(self.hover_x, self.hover_y), scale, pal,
        );
        draw_button_clipped(
            surf, text, icons, cancel_r, clip, cancel_lbl, None, true,
            cancel_r.intersect(clip).contains(self.hover_x, self.hover_y), false, scale, pal,
        );
        if en {
            self.push_hit(res_r, clip, CplHit::RestoreDefaults, CplCursor::Pointer);
        }
        self.push_hit(cancel_r, clip, CplHit::RestoreCancel, CplCursor::Pointer);
        y + btn_h + px(12, scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_page_troubleshoot<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        net_info: &HashMap<String, NetInfo>,
        socks: &[ListeningSocket],
        x: i32,
        mut y: i32,
        w: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        y = self.draw_page_header(
            surf, text, icons, i18n::tr("Logs & Network Activity"), x, y, w, clip, scale, pal,
        );

        // Elevated Summary Card (networks + firewall/logging state)
        let pad = px(14, scale);
        let mut net_lines: Vec<String> = Vec::new();
        for n in &state.networks {
            let info = net_info.get(&n.name);
            let cat = if n.category == "private" {
                i18n::tr("Private Network")
            } else {
                i18n::tr("Public Network")
            };
            let mut line = if i18n::current_locale() == "en" {
                let short_cat = if n.category == "private" { "Private" } else { "Public" };
                format!("{}: {}, {} network", n.name, n.state, short_cat)
            } else {
                format!("{}: {}, {cat}", n.name, n.state)
            };
            if let Some(i) = info {
                if !i.networks.is_empty() {
                    line.push_str("  \u{00b7}  ");
                    line.push_str(&i.networks.join(", "));
                }
                if !i.gateway.is_empty() {
                    line.push_str("  \u{00b7}  gw ");
                    line.push_str(&i.gateway);
                }
            }
            net_lines.push(line);
        }
        let summary = if i18n::current_locale() == "en" {
            format!(
                "Firewall: {}  \u{00b7}  Logging: {}  \u{00b7}  Inbound: {}  \u{00b7}  Outbound: {}  (read-only diagnostic view)",
                if state.is_live_active() { "Active" } else if state.status == "inactive" { "Off" } else { "Unknown" },
                state.logging,
                state.defaults.incoming,
                state.defaults.outgoing
            )
        } else {
            format!(
                "{}: {}  \u{00b7}  {}: {}  \u{00b7}  {}: {}  \u{00b7}  {}: {}",
                i18n::tr("Firewall"),
                match state.live_status() {
                    LiveStatus::Active => i18n::tr("Active"),
                    LiveStatus::Off => i18n::tr("Off"),
                    LiveStatus::Unknown => i18n::tr("Unknown"),
                },
                i18n::tr("Kernel Log Level"),
                state.logging,
                i18n::tr("Inbound"),
                state.defaults.incoming,
                i18n::tr("Outbound"),
                state.defaults.outgoing
            )
        };
        let tw = (w - pad * 2).max(80);
        let mut card_inner_h = measure_wrapped_height(text, &summary, tw, 11.5, scale, FontRole::UiRegular);
        for nl in &net_lines {
            card_inner_h += px(4, scale) + measure_wrapped_height(text, nl, tw, 12.0, scale, FontRole::UiRegular);
        }
        let card_h = card_inner_h + pad * 2;
        let card_r = UiRect::new(x, y, w, card_h);
        if !card_r.intersect(clip).is_empty() {
            draw_card_clipped(surf, card_r, clip, scale, &pal.tok);
            let mut cy = y + pad;
            for nl in &net_lines {
                cy += draw_wrapped_clipped(
                    surf, text, x + pad, cy, tw, clip, nl, 12.0, scale, FontRole::UiRegular,
                    pal.tok.text, false,
                ) + px(4, scale);
            }
            draw_wrapped_clipped(
                surf, text, x + pad, cy, tw, clip, &summary, 11.5, scale, FontRole::UiRegular,
                pal.tok.muted, false,
            );
        }
        y += card_h + px(14, scale);

        // Listening sockets table — exact `TableGeom` + crisp outer border directly on `pal.cp_page`
        let line_t = px(1, scale).max(1);
        let hdr_h = px(28, scale);
        let row_h = px(28, scale);
        let table_h = hdr_h + 11 * row_h + 3 * line_t;
        let sb_w = px(14, scale);
        let table_r = UiRect::new(x, y, w, table_h);

        let mut vs = verdicts(state, socks);
        vs.sort_by_key(|a| (a.scope == "loopback", a.port));

        let total_h = (vs.len() as i32) * row_h;
        let prelim_body_h = (table_h - hdr_h - 3 * line_t).max(0);
        let has_vscroll = total_h > prelim_body_h;
        let vscroll_w = if has_vscroll { sb_w } else { 0 };
        let geom = TableGeom::compute(table_r, hdr_h, line_t, line_t, vscroll_w, 0);
        self.apps_table_rect = geom.outer.intersect(clip);
        self.apps_table_geom = geom;
        self.apps_content_h = total_h;
        self.apps_max_scroll_y = (total_h - geom.body.h).max(0);
        if self.apps_scroll_y > self.apps_max_scroll_y {
            self.apps_scroll_y = self.apps_max_scroll_y;
        }

        fill_rect_clipped(surf, geom.inner, clip, pal.tok.card);

        let cols_w = compute_listen_col_widths(self.listen_col_widths, geom.body.w, scale);
        let hdr_labels = [
            i18n::tr("Program"),
            i18n::tr("Protocol"),
            i18n::tr("Port"),
            i18n::tr("Address"),
            if state.is_live_active() {
                i18n::tr("Firewall Now")
            } else {
                i18n::tr("When Turned On")
            },
        ];

        let hdr_clip = geom.header.intersect(clip);
        fill_rect_clipped(surf, geom.header, hdr_clip, pal.tok.card2);
        fill_rect_clipped(
            surf,
            UiRect::new(geom.inner.x, geom.header_sep_y, geom.inner.w, line_t),
            clip,
            pal.tok.border,
        );
        let pad_cell = px(8, scale);
        let mut cx = geom.body.x;
        for (i, &cw) in cols_w.iter().enumerate() {
            if i > 0 {
                fill_rect_clipped(
                    surf,
                    UiRect::new(cx, geom.header.y, line_t, geom.header.h),
                    hdr_clip,
                    pal.header_line,
                );
                let div_r = UiRect::new(
                    cx - px(3, scale),
                    geom.header.y,
                    px(6, scale) + line_t,
                    geom.header.h,
                );
                self.push_hit(div_r, hdr_clip, CplHit::ListenColDivider(i - 1), CplCursor::ResizeEW);
            }
            let cell_hdr_clip = UiRect::new(cx, geom.header.y, cw, geom.header.h).intersect(hdr_clip);
            draw_text_elided_cy_clipped(
                surf,
                text,
                cx + pad_cell,
                geom.header.y,
                geom.header.h,
                (cw - pad_cell * 2).max(0),
                cell_hdr_clip,
                hdr_labels[i],
                11.5,
                scale,
                FontRole::UiBold,
                pal.tok.muted,
            );
            cx += cw;
        }
        if has_vscroll {
            fill_rect_clipped(
                surf,
                UiRect::new(geom.body.right(), geom.header.y, line_t, geom.header.h),
                hdr_clip,
                pal.header_line,
            );
        }

        let body_clip = geom.body.intersect(clip);
        let ic_sz = px(14, scale);
        for (i, v) in vs.iter().enumerate() {
            let ry = geom.body.y + (i as i32) * row_h - self.apps_scroll_y;
            if ry + row_h <= body_clip.y || ry >= body_clip.bottom() {
                continue;
            }
            let row_r = UiRect::new(geom.body.x, ry, geom.body.w, row_h);
            let row_vis = row_r.intersect(body_clip);
            if row_vis.is_empty() {
                continue;
            }
            if row_vis.contains(self.hover_x, self.hover_y) {
                fill_rect_clipped(surf, row_r, body_clip, pal.tok.hover);
            } else if i % 2 == 1 {
                fill_rect_clipped(
                    surf,
                    row_r,
                    body_clip,
                    mix_rgb(pal.tok.card, pal.tok.card2, 0.32),
                );
            }

            let ic = if v.verdict.starts_with("blocked") {
                "block"
            } else if v.verdict == "allowed" {
                "allow"
            } else {
                "allow_off"
            };
            let proc_name = if v.process.is_empty() {
                i18n::tr("(system / other user)")
            } else {
                v.process.as_str()
            };
            let verdict_ui = i18n::tr_dyn(&v.verdict);
            let why_ui = i18n::tr_dyn(&v.why);
            let v_cap = capitalize_first(&verdict_ui);
            let v_text = format!("{v_cap}: {why_ui}");
            let port_s = v.port.to_string();
            let proto_s = v.proto.to_ascii_uppercase();
            let vals = [
                proc_name,
                proto_s.as_str(),
                port_s.as_str(),
                v.address.as_str(),
                v_text.as_str(),
            ];

            let mut rx = geom.body.x;
            for (col_i, &cw) in cols_w.iter().enumerate() {
                let cell_clip = UiRect::new(rx, ry, cw, row_h).intersect(body_clip);
                let tx_off = if col_i == 0 {
                    icons.blit_clipped(
                        surf,
                        rx + pad_cell,
                        ry + (row_h - ic_sz) / 2,
                        cell_clip,
                        ic,
                        ic_sz as u32,
                        pal,
                    );
                    pad_cell + ic_sz + px(7, scale)
                } else {
                    pad_cell
                };
                let max_text_w = (cw - tx_off - pad_cell).max(0);
                let fg = if col_i == 4 {
                    if v.verdict.starts_with("blocked") {
                        pal.tok.danger
                    } else if v.verdict == "allowed" {
                        pal.tok.success
                    } else {
                        pal.tok.muted
                    }
                } else {
                    pal.tok.text
                };
                let role = if matches!(col_i, 1 | 2) {
                    FontRole::Mono
                } else {
                    FontRole::UiRegular
                };
                draw_text_elided_cy_clipped(
                    surf,
                    text,
                    rx + tx_off,
                    ry,
                    row_h,
                    max_text_w,
                    cell_clip,
                    vals[col_i],
                    11.5,
                    scale,
                    role,
                    fg,
                );
                rx += cw;
            }
        }

        if has_vscroll {
            let vis_track = geom.vscroll.intersect(clip);
            let min_thumb = (geom.vscroll.w * 2).max(24).min(geom.vscroll.h);
            let min_hit_w = (14.0 * scale).round() as i32;
            self.apps_vscroll = if !vis_track.is_empty() {
                VScrollbar::compute(
                    geom.vscroll.x, geom.vscroll.y, geom.vscroll.w, geom.vscroll.h,
                    geom.body.h, total_h, self.apps_scroll_y, min_thumb, min_hit_w,
                )
            } else {
                None
            };
            let hov = self.apps_vscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(CplDrag::TableScroll { .. }));
            self.apps_vscroll_thumb = draw_vscrollbar_clipped(
                surf, geom.vscroll, clip, total_h, geom.body.h, self.apps_scroll_y, hov, pal,
            );
        }
        stroke_rect_clipped(surf, geom.outer, line_t, clip, pal.border);

        y + table_h + px(12, scale)
    }
}

/// Draw a sleek Code C segmented `Block | Allow` policy pill indicator.
#[allow(clippy::too_many_arguments)]
fn draw_segmented_block_allow<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    rect: UiRect,
    clip: UiRect,
    block_active: bool,
    allow_active: bool,
    scale: f32,
    pal: &Palette,
) {
    let vis = rect.intersect(clip);
    if vis.is_empty() {
        return;
    }
    let rad = pal.pill_radius(rect.w, rect.h, scale);
    let bw = px(1, scale).max(1);
    fill_rounded_rect_clipped(surf, rect, rad, clip, pal.tok.card2);
    stroke_rounded_rect_clipped(surf, rect, rad, bw, clip, pal.tok.border);

    let pad = px(2, scale).max(2);
    let inner_h = (rect.h - pad * 2).max(8);
    let half_w = (rect.w - pad * 2) / 2;
    let left_r = UiRect::new(rect.x + pad, rect.y + pad, half_w, inner_h);
    let right_r = UiRect::new(left_r.right(), rect.y + pad, rect.right() - pad - left_r.right(), inner_h);

    let (lb_bg, lb_fg): (Option<Rgb>, Rgb) = if block_active {
        (
            Some(mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.16 } else { 0.28 })),
            if pal.is_light { pal.tok.danger } else { (255, 190, 190) },
        )
    } else {
        (None, pal.tok.muted)
    };
    let (rb_bg, rb_fg): (Option<Rgb>, Rgb) = if allow_active {
        (
            Some(mix_rgb(pal.tok.card, pal.tok.success, if pal.is_light { 0.16 } else { 0.28 })),
            if pal.is_light { pal.tok.success } else { (167, 243, 208) },
        )
    } else {
        (None, pal.tok.muted)
    };

    let seg_rad = pal.pill_radius(half_w, inner_h, scale);
    if let Some(bg) = lb_bg {
        fill_rounded_rect_clipped(surf, left_r, seg_rad, clip, bg);
    }
    if let Some(bg) = rb_bg {
        fill_rounded_rect_clipped(surf, right_r, seg_rad, clip, bg);
    }
    let blk_lbl = i18n::tr("Block");
    let alw_lbl = i18n::tr("Allow");
    let tw1 = text.measure_width(blk_lbl, 11.0, scale, FontRole::UiBold);
    draw_text_centered_y_clipped(
        surf, text, left_r.x + ((left_r.w - tw1) / 2).max(2), left_r.y, left_r.h,
        left_r.intersect(clip), blk_lbl, 11.0, scale,
        if block_active { FontRole::UiBold } else { FontRole::UiRegular }, lb_fg,
    );
    let tw2 = text.measure_width(alw_lbl, 11.0, scale, FontRole::UiBold);
    draw_text_centered_y_clipped(
        surf, text, right_r.x + ((right_r.w - tw2) / 2).max(2), right_r.y, right_r.h,
        right_r.intersect(clip), alw_lbl, 11.0, scale,
        if allow_active { FontRole::UiBold } else { FontRole::UiRegular }, rb_fg,
    );
}

pub(crate) fn tr_profile_ui(s: &str) -> Cow<'_, str> {
    if i18n::current_locale() == "en" {
        return Cow::Borrowed(s);
    }
    match s {
        "All" => Cow::Borrowed(i18n::tr("All")),
        "Private" => Cow::Borrowed(i18n::tr("Private")),
        "Public" => Cow::Borrowed(i18n::tr("Public Network")),
        _ => {
            if s.contains("Private") || s.contains("Public") {
                Cow::Owned(
                    s.split(", ")
                        .map(|part| match part {
                            "Private" => i18n::tr("Private"),
                            "Public" => i18n::tr("Public Network"),
                            other => other,
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            } else {
                i18n::tr_dyn(s)
            }
        }
    }
}

/// Compute 5 physical column widths for the Listening table whose sum is ALWAYS `<= body_w`
/// (and equals `body_w` whenever `body_w > 0`), preventing any right-edge or scrollbar bleed.
pub fn compute_listen_col_widths(logical_first4: [i32; 4], body_w: i32, scale: f32) -> [i32; 5] {
    if body_w <= 0 {
        return [0; 5];
    }
    let mut cols = [
        px(logical_first4[0], scale),
        px(logical_first4[1], scale),
        px(logical_first4[2], scale),
        px(logical_first4[3], scale),
    ];
    let min_last = px(150, scale).min(body_w / 2);
    let budget4 = (body_w - min_last).max(0);
    let sum4: i32 = cols.iter().sum();
    if sum4 > budget4 && sum4 > 0 {
        let ratio = budget4 as f32 / sum4 as f32;
        let mut used = 0;
        for c in &mut cols {
            let w = ((*c as f32) * ratio).floor() as i32;
            *c = w.max(0);
            used += *c;
        }
        if used > budget4 {
            let mut excess = used - budget4;
            for c in cols.iter_mut().rev() {
                let take = excess.min(*c);
                *c -= take;
                excess -= take;
            }
        }
    }
    let final_sum4: i32 = cols.iter().sum();
    let last_w = (body_w - final_sum4).max(0);
    [cols[0], cols[1], cols[2], cols[3], last_w]
}

fn capitalize_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

/// Allowed apps search: `q_low` is the already lower-cased query. Full Unicode lower-casing,
/// so a Ukrainian query matches whatever case the user typed.
pub(crate) fn app_matches_query(a: &AllowedAppRow, q_low: &str) -> bool {
    a.name.to_lowercase().contains(q_low)
        || i18n::tr_dyn(&a.name).to_lowercase().contains(q_low)
        || a.ports.to_lowercase().contains(q_low)
        || a.description.to_lowercase().contains(q_low)
}

/// Port chip text for the Allowed apps list: `|` separators shown as ", ", cut to 21 characters
/// plus an ellipsis. Counts characters, not bytes, so a profile with non-ASCII text never panics.
pub(crate) fn short_port_badge(ports: &str) -> String {
    let clean = ports.replace('|', ", ");
    if clean.chars().count() > 22 {
        let head: String = clean.chars().take(21).collect();
        format!("{head}\u{2026}")
    } else {
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Palette;
    use crate::ui_draw::MemSurface;
    use std::sync::Mutex;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleRestore(&'static str);
    impl Drop for LocaleRestore {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(self.0);
        }
    }

    #[test]
    fn test_strip_legacy_applet_tags_en_and_uk() {
        let _lock = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = LocaleRestore(i18n::current_locale());

        let _ = i18n::set_active_locale("en");
        let en_about = strip_legacy_applet_tags(i18n::tr(
            "Control Panel overview (firewall.cpl) + Advanced Security console (wf.msc).",
        ));
        assert!(!en_about.contains("firewall.cpl"));
        assert!(!en_about.contains("wf.msc"));
        let en_adv = strip_legacy_applet_tags(i18n::tr("Advanced Security (wf.msc)"));
        assert_eq!(en_adv, "Advanced Security");

        let _ = i18n::set_active_locale("uk");
        let uk_about = strip_legacy_applet_tags(i18n::tr(
            "Control Panel overview (firewall.cpl) + Advanced Security console (wf.msc).",
        ));
        assert!(!uk_about.contains("firewall.cpl"));
        assert!(!uk_about.contains("wf.msc"));
        let uk_adv = strip_legacy_applet_tags(i18n::tr("Advanced Security (wf.msc)"));
        assert!(!uk_adv.contains("wf.msc"));
        assert_eq!(uk_adv, "Розширена безпека");
    }

    #[test]
    fn test_uk_policy_card_stacks_and_kpi_cards_wrap_cleanly() {
        let _lock = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = LocaleRestore(i18n::current_locale());
        let _ = i18n::set_active_locale("uk");

        let scale = 2.0f32;
        let mut surf = MemSurface::new(1600, 1200);
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut icons = FirewallIcons::new();
        let state = FirewallState::default();
        let pal = Palette::from_mode(false, "#38bdf8");
        let mut view = CplView::new(CplPage::Status);
        let clip = UiRect::new(0, 0, 1600, 1200);
        let card_w = px(620, scale);

        let y0 = px(20, scale);
        let y_after_stats = view.draw_stats_row(
            &mut surf, &mut text, &mut icons, &state, px(20, scale), y0, card_w, clip, scale, &pal,
        );
        // UK "Правила для вхідних підключень" wraps to 2 lines -> card expands beyond 74 lpx.
        let stats_card_h = y_after_stats - y0 - px(14, scale);
        assert!(
            stats_card_h > px(74, scale),
            "expected UK KPI cards to expand for 2-line wrap, got {stats_card_h}px"
        );

        let y_after_pol = view.draw_policy_summary_card(
            &mut surf,
            &mut text,
            &mut icons,
            &state,
            px(20, scale),
            y_after_stats,
            card_w,
            clip,
            scale,
            &pal,
        );
        // UK "Типово для вхідних" / "Типово для вихідних" stack cleanly above [Block | Allow] -> 82 lpx card.
        let pol_card_h = y_after_pol - y_after_stats - px(16, scale);
        assert_eq!(
            pol_card_h,
            px(82, scale),
            "expected UK policy summary card to use stacked 82 lpx layout, got {pol_card_h}px"
        );
    }
}
