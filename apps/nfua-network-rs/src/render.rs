//! Pixel-perfect 200% HiDPI **C6 — Titanium Neon** (Code C — Soft Fluent) renderer
//! for every page & dialog of `nfua-network-rs`.

use crate::actions;
use crate::consts as K;
use crate::diagnose;
use crate::draw::{self, sc, Rect};
use crate::icons::{self, NetIconCache};
use crate::ipconf;
use crate::linkinfo;
use crate::model;
use crate::regdomain;
use crate::state::{FieldId, HitAction, HitZone, UiState, ViewMode};
use crate::theme::{NetPalette, Rgb};
use crate::wifi;
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::ensure_visible_on_bg;
use nfua_common_rs::xcursor::CursorKind;

pub fn render(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    st.hits.clear();
    st.menubar_rects.clear();
    st.scroll_track = Rect::default();
    st.scroll_thumb = None;

    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w <= 0 || h <= 0 {
        return;
    }

    match st.view.clone() {
        ViewMode::Main { page } => render_main(surf, text, icons_cache, st, pal, scale, &page),
        ViewMode::Adapters => render_adapters(surf, text, icons_cache, st, pal, scale),
        ViewMode::StatusDialog { iface } => {
            render_status_dialog(surf, text, icons_cache, st, pal, scale, &iface)
        }
        ViewMode::DetailsDialog { iface } => {
            render_details_dialog(surf, text, st, pal, scale, &iface)
        }
        ViewMode::PropertiesDialog { profile_path } => {
            render_properties_dialog(surf, text, icons_cache, st, pal, scale, &profile_path)
        }
        ViewMode::IpDialog { profile_path, fam } => {
            render_ip_dialog(surf, text, st, pal, scale, &profile_path, fam)
        }
        ViewMode::AdvancedIpDialog { profile_path, fam } => {
            render_advanced_ip_dialog(surf, text, st, pal, scale, &profile_path, fam)
        }
        ViewMode::KnownNetworksDialog => {
            render_known_networks_dialog(surf, text, st, pal, scale)
        }
        ViewMode::RegDomainDialog => render_regdomain_dialog(surf, text, st, pal, scale),
        ViewMode::ConfigureDialog { profile_path } => {
            render_configure_dialog(surf, text, st, pal, scale, &profile_path)
        }
        ViewMode::DiagnoseDialog { iface } => {
            render_diagnose_dialog(surf, text, icons_cache, st, pal, scale, &iface)
        }
        ViewMode::ResetDialog => render_reset_dialog(surf, text, icons_cache, st, pal, scale),
        ViewMode::OverviewDialog => render_overview_dialog(surf, text, st, pal, scale),
        ViewMode::KeepDialog => render_keep_dialog(surf, text, st, pal, scale),
    }
}

fn push_hit(st: &mut UiState, rect: Rect, action: HitAction, cursor: CursorKind) {
    st.hits.push(HitZone {
        rect,
        action,
        cursor,
    });
}

fn push_hit_clipped(
    st: &mut UiState,
    rect: Rect,
    clip_top: i32,
    clip_bot: i32,
    action: HitAction,
    cursor: CursorKind,
) {
    let y0 = rect.y.max(clip_top);
    let y1 = (rect.y + rect.h).min(clip_bot);
    if y1 > y0 && rect.w > 0 {
        st.hits.push(HitZone {
            rect: Rect::new(rect.x, y0, rect.w, y1 - y0),
            action,
            cursor,
        });
    }
}

fn is_hovered(st: &UiState, rect: Rect) -> bool {
    rect.contains(st.mouse_x, st.mouse_y)
}

fn is_hovered_clipped(st: &UiState, rect: Rect, clip_top: i32, clip_bot: i32) -> bool {
    let y0 = rect.y.max(clip_top);
    let y1 = (rect.y + rect.h).min(clip_bot);
    y1 > y0 && Rect::new(rect.x, y0, rect.w, y1 - y0).contains(st.mouse_x, st.mouse_y)
}

fn draw_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    msg: &str,
    pal: &NetPalette,
    scale: f32,
) -> i32 {
    if msg.is_empty() {
        return 0;
    }
    let pad_x = sc(14.0, scale);
    let pad_y = sc(8.0, scale);
    let text_h =
        draw::measure_wrapped_height(text, msg, w - 2 * pad_x, 11.8, scale, FontRole::UiRegular);
    let bh = text_h + 2 * pad_y;
    surf.fill_rect(x, y, w, bh, pal.yellow_bg);
    let line_t = sc(1.0, scale).max(1);
    surf.fill_rect(x, y + bh - line_t, w, line_t, pal.yellow_line);
    draw::draw_wrapped_text(
        surf,
        text,
        x + pad_x,
        y + pad_y,
        w - 2 * pad_x,
        y,
        y + bh,
        msg,
        11.8,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    bh
}

fn banner_message(st: &UiState) -> String {
    if !st.snap.running {
        format!(
            "NetworkManager is not running: nothing can be shown or changed. ({})",
            st.snap.error.as_deref().unwrap_or("")
        )
    } else if let Some(ref g) = st.gate {
        g.clone()
    } else {
        String::new()
    }
}

fn pill_btn_width(text: &mut TextEngine, label: &str, min_lpx: f32, scale: f32) -> i32 {
    let w = text
        .layout_line(label, 12.0, scale, FontRole::UiBold)
        .width_phys
        + sc(28.0, scale);
    w.max(sc(min_lpx, scale))
}

#[allow(clippy::too_many_arguments)]
fn draw_page_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    clip_top: i32,
    clip_bot: i32,
    title: &str,
    subtitle: &str,
    scale: f32,
    pal: &NetPalette,
) -> i32 {
    let lay = text.layout_line(title, 22.0, scale, FontRole::UiBold);
    draw::draw_text_clipped(
        surf,
        text,
        x,
        y + lay.ascent_phys,
        x + max_w,
        clip_top,
        clip_bot,
        title,
        22.0,
        scale,
        FontRole::UiBold,
        pal.page_text,
    );
    let mut cy = y + lay.line_height_phys;
    if !subtitle.is_empty() {
        cy += sc(2.0, scale);
        cy = draw::draw_wrapped_text(
            surf,
            text,
            x,
            cy,
            max_w,
            clip_top,
            clip_bot,
            subtitle,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    cy + sc(14.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_section_title(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    clip_top: i32,
    clip_bot: i32,
    title: &str,
    scale: f32,
    pal: &NetPalette,
) -> i32 {
    let lay = text.layout_line(title, 14.2, scale, FontRole::UiBold);
    draw::draw_text_clipped(
        surf,
        text,
        x,
        y + lay.ascent_phys,
        x + max_w,
        clip_top,
        clip_bot,
        title,
        14.2,
        scale,
        FontRole::UiBold,
        pal.page_text,
    );
    y + lay.line_height_phys + sc(8.0, scale)
}

/// Interactive setting row inside an elevated `12 lpx` card with icon well, bold title,
/// muted description, rounded hover highlight, and right chevron `›`.
#[allow(clippy::too_many_arguments)]
fn draw_settings_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    card_x: i32,
    row_y: i32,
    card_w: i32,
    row_h: i32,
    clip_top: i32,
    clip_bot: i32,
    icon_slot: &str,
    icon_tint: Option<Rgb>,
    title: &str,
    desc: &str,
    enabled: bool,
    draw_sep_below: bool,
    action: HitAction,
) {
    let inset_x = sc(6.0, scale);
    let inset_y = sc(4.0, scale);
    let hit_r = Rect::new(
        card_x + inset_x,
        row_y + inset_y,
        (card_w - 2 * inset_x).max(20),
        (row_h - 2 * inset_y).max(20),
    );
    let hov = enabled && is_hovered_clipped(st, hit_r, clip_top, clip_bot);
    if hov {
        let rr = ModernTokens::radius_px(pal.tok.r_tile, hit_r.w, hit_r.h, scale);
        draw::fill_rounded_rect_clipped(
            surf,
            hit_r.x,
            hit_r.y,
            hit_r.w,
            hit_r.h,
            rr,
            clip_top,
            clip_bot,
            pal.tok.hover,
        );
    }

    // Icon well
    let well_sz = sc(34.0, scale);
    let well_x = card_x + sc(16.0, scale);
    let well_y = row_y + (row_h - well_sz) / 2;
    let well_r = ModernTokens::radius_px(8, well_sz, well_sz, scale);
    let well_bg = if hov {
        mix_rgb(pal.card2, pal.tok.hover, 0.35)
    } else {
        pal.card2
    };
    draw::fill_rounded_rect_clipped(
        surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
    );
    let base_tint = icon_tint.unwrap_or(pal.accent);
    let ic_col = if enabled {
        ensure_visible_on_bg(base_tint, well_bg, 3.5)
    } else {
        pal.text_disabled
    };
    let ic_sz = sc(18.0, scale) as u32;
    if let Some(pix) = icons_cache.get(icon_slot, ic_sz, ic_col) {
        draw::blit_icon_clipped(
            surf,
            well_x + (well_sz - pix.w as i32) / 2,
            well_y + (well_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }

    let tx = well_x + well_sz + sc(12.0, scale);
    let chev_x = card_x + card_w - sc(20.0, scale);
    let max_tx = chev_x - sc(16.0, scale);
    let avail_w = (max_tx - tx).max(40);

    let title_col = if enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    let desc_col = if enabled {
        pal.text_dim
    } else {
        pal.text_disabled
    };

    let t_elided = text.elide_right(title, avail_w, 12.6, scale, FontRole::UiBold);
    let t_lay = text.layout_line(&t_elided, 12.6, scale, FontRole::UiBold);
    if desc.is_empty() {
        let base = row_y + (row_h + t_lay.ascent_phys - t_lay.descent_phys) / 2;
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            base,
            max_tx,
            clip_top,
            clip_bot,
            &t_elided,
            12.6,
            scale,
            FontRole::UiBold,
            title_col,
        );
    } else {
        let d_elided = text.elide_right(desc, avail_w, 11.4, scale, FontRole::UiRegular);
        let d_lay = text.layout_line(&d_elided, 11.4, scale, FontRole::UiRegular);
        let gap = sc(2.0, scale);
        let block_h = t_lay.line_height_phys + gap + d_lay.line_height_phys;
        let top_y = row_y + (row_h - block_h) / 2;
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + t_lay.ascent_phys,
            max_tx,
            clip_top,
            clip_bot,
            &t_elided,
            12.6,
            scale,
            FontRole::UiBold,
            title_col,
        );
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + t_lay.line_height_phys + gap + d_lay.ascent_phys,
            max_tx,
            clip_top,
            clip_bot,
            &d_elided,
            11.4,
            scale,
            FontRole::UiRegular,
            desc_col,
        );
    }

    draw::draw_chevron_right(
        surf,
        chev_x,
        row_y + row_h / 2,
        sc(13.0, scale),
        scale,
        clip_top,
        clip_bot,
        if enabled {
            if hov {
                pal.text
            } else {
                pal.text_dim
            }
        } else {
            pal.text_disabled
        },
    );

    if draw_sep_below {
        let sep_pad = sc(16.0, scale);
        draw::fill_rect_clipped(
            surf,
            card_x + sep_pad,
            row_y + row_h - sc(1.0, scale).max(1),
            card_w - 2 * sep_pad,
            sc(1.0, scale).max(1),
            clip_top,
            clip_bot,
            pal.border,
        );
    }

    if enabled {
        push_hit_clipped(st, hit_r, clip_top, clip_bot, action, CursorKind::Pointer);
    }
}

fn render_main(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    page: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.page);

    // 1. Sleek Left Navigation Sidebar (#0c0e13 dark / #eff1f6 light)
    let nav_w = sc(228.0, scale).min(w / 3);
    let line_t = sc(1.0, scale).max(1);
    surf.fill_rect(0, 0, nav_w, h, pal.nav);
    surf.fill_rect(nav_w - line_t, 0, line_t, h, pal.border);

    // Bold header ("Network & Internet") + subtle subtitle ("Connections & adapters")
    let pad_x = sc(8.0, scale);
    let header_x = sc(16.0, scale);
    let head_y = sc(18.0, scale);
    let head_lay = text.layout_line("Network & Internet", 15.2, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        header_x,
        head_y + head_lay.ascent_phys,
        nav_w - sc(12.0, scale),
        "Network & Internet",
        15.2,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let sub_y = head_y + head_lay.line_height_phys + sc(1.0, scale);
    let sub_lay = text.layout_line("Connections & adapters", 11.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        header_x,
        sub_y + sub_lay.ascent_phys,
        nav_w - sc(12.0, scale),
        "Connections & adapters",
        11.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Symmetric 8 lpx horizontal inset, 10 lpx (r_tile) rounded nav rows, 4 lpx inset vertical accent bar
    let row_h = sc(36.0, scale);
    let row_gap = sc(4.0, scale);
    let row_w = (nav_w - line_t - 2 * pad_x).max(40);
    let tile_r = ModernTokens::radius_px(pal.tok.r_tile, row_w, row_h, scale);
    let bar_w = sc(pal.tok.accent_bar_w as f32, scale).max(3);
    let ic_sz = sc(17.0, scale) as u32;
    let mut ny = sub_y + sub_lay.line_height_phys + sc(16.0, scale);

    for &(key, label, slot) in K::NAV_PAGES {
        let r = Rect::new(pad_x, ny, row_w, row_h);
        let selected = key == page;
        let hovered = is_hovered(st, r);

        if selected {
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, tile_r, 0, h, pal.nav_sel);
            let bar_h = (row_h - sc(14.0, scale)).max(sc(12.0, scale));
            let bar_x = r.x + sc(4.0, scale);
            let bar_y = r.y + (row_h - bar_h) / 2;
            draw::fill_rounded_rect_clipped(
                surf,
                bar_x,
                bar_y,
                bar_w,
                bar_h,
                bar_w / 2,
                0,
                h,
                pal.nav_bar,
            );
        } else if hovered {
            draw::fill_rounded_rect_clipped(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                tile_r,
                0,
                h,
                pal.tok.hover,
            );
        }

        let ic_col = if selected {
            pal.nav_icon_active
        } else if hovered {
            pal.text
        } else {
            pal.text_dim
        };
        if let Some(pix) = icons_cache.get(slot, ic_sz, ic_col) {
            let ix = r.x + sc(15.0, scale);
            let iy = r.y + (row_h - pix.h as i32) / 2;
            surf.blit_icon(ix, iy, pix);
        }

        let role = if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tcol = if selected || hovered {
            pal.text
        } else {
            pal.text_dim
        };
        let lay = text.layout_line(label, 12.4, scale, role);
        let baseline = r.y + (row_h + lay.ascent_phys - lay.descent_phys) / 2;
        surf.draw_text(
            text,
            r.x + sc(41.0, scale),
            baseline,
            r.x + r.w - sc(8.0, scale),
            label,
            12.4,
            scale,
            role,
            tcol,
        );
        push_hit(st, r, HitAction::NavPage(key.to_string()), CursorKind::Pointer);
        ny += row_h + row_gap;
    }

    // Sidebar bottom status footer (live link pill if vertical room permits)
    let foot_h = sc(60.0, scale);
    if h - foot_h > ny + sc(12.0, scale) {
        let foot_y = h - foot_h;
        surf.fill_rect(pad_x + sc(4.0, scale), foot_y, row_w - sc(8.0, scale), line_t, pal.border);
        let primary = model::primary_device(&st.snap);
        let ap_on = st.snap.running && actions::airplane_on(&st.snap);
        let (lbl, bg, bdr, fg, dot) = if !st.snap.running {
            (
                "Service stopped",
                pal.red_bg,
                pal.red_line,
                ensure_visible_on_bg(pal.red, pal.red_bg, 4.5),
                pal.red,
            )
        } else if primary.is_some() && st.snap.connectivity == K::CONN_FULL {
            (
                "Internet",
                pal.green_bg,
                pal.green_line,
                ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
                pal.green,
            )
        } else if primary.is_some() {
            (
                "Limited",
                pal.yellow_bg,
                pal.yellow_line,
                ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                pal.yellow,
            )
        } else if ap_on {
            (
                "Airplane mode",
                pal.yellow_bg,
                pal.yellow_line,
                ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                pal.yellow,
            )
        } else {
            ("Offline", pal.card2, pal.border, pal.text_dim, pal.text_dim)
        };
        let pw = draw::measure_status_pill_w(text, lbl, true, scale).min(row_w - sc(8.0, scale));
        let ph = sc(24.0, scale);
        let pr = Rect::new(pad_x + sc(6.0, scale), foot_y + sc(11.0, scale), pw, ph);
        draw::draw_status_pill(surf, text, pr, lbl, bg, bdr, fg, Some(dot), scale, 0, h);
        let foot_sub = primary
            .map(|d| {
                if d.connection_id.is_empty() {
                    d.iface.as_str()
                } else {
                    d.connection_id.as_str()
                }
            })
            .unwrap_or("No active adapter");
        let f_elided = text.elide_right(foot_sub, row_w - sc(16.0, scale), 10.8, scale, FontRole::UiRegular);
        let f_lay = text.layout_line(&f_elided, 10.8, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad_x + sc(8.0, scale),
            pr.y + pr.h + sc(5.0, scale) + f_lay.ascent_phys,
            nav_w - sc(12.0, scale),
            &f_elided,
            10.8,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // 2. Right page content area (scrollable)
    let page_x = nav_w;
    let page_w = (w - nav_w).max(1);
    let bmsg = banner_message(st);
    let top_y = draw_banner(surf, text, page_x, 0, page_w, &bmsg, pal, scale);

    let sb_w = sc(12.0, scale);
    let pad_content_x = sc(26.0, scale);
    let content_x = page_x + pad_content_x;
    let content_w = (page_w - 2 * pad_content_x - sb_w).max(sc(260.0, scale));
    let clip_top = top_y;
    let clip_bot = h;
    st.viewport_h = (h - top_y).max(1);

    let y_start = top_y + sc(20.0, scale) - st.scroll_y;
    let y_end = match page {
        "status" => render_page_status(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "ethernet" => render_page_ethernet(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "wifi" => render_page_wifi(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "airplane" => render_page_airplane(
            surf, text, st, pal, scale, content_x, y_start, content_w, clip_top, clip_bot,
        ),
        "hotspot" => render_page_hotspot(
            surf, text, st, pal, scale, content_x, y_start, content_w, clip_top, clip_bot,
        ),
        "vpn" => render_page_vpn(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "proxy" => render_page_proxy(
            surf, text, st, pal, scale, content_x, y_start, content_w, clip_top, clip_bot,
        ),
        _ => render_page_status(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
    };

    st.content_h = (y_end - y_start) + sc(42.0, scale);
    let max_scroll = (st.content_h - st.viewport_h).max(0);
    if st.scroll_y > max_scroll {
        st.scroll_y = max_scroll;
    }

    let sb_rect = Rect::new(w - sb_w, top_y, sb_w, st.viewport_h);
    let sb_hov = st.scroll_dragging || is_hovered(st, sb_rect);
    if let Some(thumb) = draw::draw_scrollbar(
        surf,
        sb_rect.x,
        sb_rect.y,
        sb_rect.w,
        sb_rect.h,
        st.content_h,
        st.scroll_y,
        sb_hov,
        scale,
        pal,
    ) {
        st.scroll_track = sb_rect;
        st.scroll_thumb = Some(thumb);
    }

    // Optional floating toast pill at bottom-right
    if !st.toast_msg.is_empty() {
        let lay = text.layout_line(&st.toast_msg, 11.5, scale, FontRole::UiBold);
        let tw = (lay.width_phys + sc(26.0, scale)).min(page_w - sc(32.0, scale));
        let th = sc(30.0, scale);
        let tx = w - tw - sc(18.0, scale);
        let ty = h - th - sc(14.0, scale);
        let r = ModernTokens::radius_px(999, tw, th, scale);
        draw::fill_rounded_rect_clipped(surf, tx, ty, tw, th, r, 0, h, pal.card);
        draw::stroke_rounded_rect_clipped(
            surf,
            tx,
            ty,
            tw,
            th,
            r,
            sc(1.0, scale).max(1),
            0,
            h,
            pal.accent,
        );
        surf.draw_text(
            text,
            tx + sc(13.0, scale),
            ty + (th + lay.ascent_phys - lay.descent_phys) / 2,
            tx + tw - sc(10.0, scale),
            &st.toast_msg,
            11.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_page_status(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Status",
        "Overview of your active connection and network tools",
        scale,
        pal,
    );

    let primary = model::primary_device(&st.snap).cloned();
    let inet = st.snap.running && st.snap.connectivity == K::CONN_FULL && primary.is_some();
    let ap_on = st.snap.running && actions::airplane_on(&st.snap);

    let (state_txt, sub_txt, pill_lbl, pill_bg, pill_bdr, pill_fg, pill_dot) = if !st.snap.running {
        (
            "NetworkManager is not running",
            "The network service of this computer is stopped, so nothing can be shown or changed.",
            "Service Stopped",
            pal.red_bg,
            pal.red_line,
            ensure_visible_on_bg(pal.red, pal.red_bg, 4.5),
            pal.red,
        )
    } else if primary.is_none() && ap_on {
        (
            "Airplane mode is on",
            "All wireless radios are turned off. Turn off airplane mode or plug in an Ethernet cable.",
            "Airplane Mode",
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            pal.yellow,
        )
    } else if primary.is_none() {
        (
            "You're not connected",
            "No network connection is in use. Plug in a cable or pick a Wi-Fi network.",
            "Offline",
            pal.card2,
            pal.border_strong,
            pal.text_dim,
            pal.text_dim,
        )
    } else if st.snap.connectivity == K::CONN_FULL {
        (
            "You're connected to the Internet",
            "If you have a limited data plan, you can make this network a metered connection or change other properties.",
            "Connected",
            pal.green_bg,
            pal.green_line,
            ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
            pal.green,
        )
    } else if st.snap.connectivity == K::CONN_UNKNOWN {
        (
            "You're connected",
            "If you have a limited data plan, you can make this network a metered connection or change other properties.",
            "Connected",
            pal.green_bg,
            pal.green_line,
            ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
            pal.green,
        )
    } else if st.snap.connectivity == K::CONN_PORTAL {
        (
            "Sign in to this network",
            "A sign-in page stands between this network and the Internet: open a web browser.",
            "Sign-in Required",
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            pal.yellow,
        )
    } else {
        (
            "No Internet access",
            "This computer is on a network, but the Internet does not answer through it.",
            "No Internet",
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            pal.yellow,
        )
    };

    // Pre-measure Elevated Hero Connectivity Card height
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let diag_h = sc(62.0, scale);
    let big_lay = text.layout_line(state_txt, 16.0, scale, FontRole::UiBold);
    let sub_h =
        draw::measure_wrapped_height(text, sub_txt, inner_w, 12.0, scale, FontRole::UiRegular);
    let strip_h = if primary.is_some() { sc(54.0, scale) } else { 0 };
    let btn_h = sc(30.0, scale);
    let actions_h = if primary.is_some() {
        sc(12.0, scale) + btn_h
    } else {
        0
    };
    let hero_h = pad
        + diag_h
        + sc(10.0, scale)
        + big_lay.line_height_phys
        + sc(4.0, scale)
        + sub_h
        + if primary.is_some() {
            sc(12.0, scale) + strip_h + actions_h
        } else {
            0
        }
        + pad;

    let hero_r = Rect::new(x, y, w, hero_h);
    draw::draw_card_clipped(surf, hero_r, clip_top, clip_bot, scale, &pal.tok);

    // Top-right Status Pill inside Hero Card
    let pill_w = draw::measure_status_pill_w(text, pill_lbl, true, scale);
    let pill_h = sc(26.0, scale);
    let pill_r = Rect::new(hero_r.x + hero_r.w - pad - pill_w, hero_r.y + pad, pill_w, pill_h);
    draw::draw_status_pill(
        surf,
        text,
        pill_r,
        pill_lbl,
        pill_bg,
        pill_bdr,
        pill_fg,
        Some(pill_dot),
        scale,
        clip_top,
        clip_bot,
    );

    // Diagram: This PC — Adapter — Internet with glowing green/accent connection lines
    let mut hy = hero_r.y + pad;
    let node_sz = sc(44.0, scale);
    let mid_node_sz = sc(40.0, scale);
    let line_w = sc(44.0, scale);
    let line_gap = sc(6.0, scale);
    let node_cy = hy + node_sz / 2;
    let tile_r = ModernTokens::radius_px(10, node_sz, node_sz, scale);
    let bw = sc(1.0, scale).max(1);

    let line1_active = primary.is_some();
    let line1_col = if inet {
        pal.green
    } else if line1_active {
        pal.accent
    } else {
        pal.border_strong
    };
    let line2_active = inet;
    let line2_col = if inet {
        pal.green
    } else if primary.is_some() && st.snap.connectivity != K::CONN_FULL {
        pal.yellow
    } else {
        pal.border_strong
    };

    // Node 1: This PC
    let pc_x = x + pad;
    draw::fill_rounded_rect_clipped(
        surf, pc_x, hy, node_sz, node_sz, tile_r, clip_top, clip_bot, pal.card2,
    );
    draw::stroke_rounded_rect_clipped(
        surf, pc_x, hy, node_sz, node_sz, tile_r, bw, clip_top, clip_bot, pal.border,
    );
    if let Some(pix) = icons_cache.get("network.status-pc", sc(24.0, scale) as u32, pal.text) {
        draw::blit_icon_clipped(
            surf,
            pc_x + (node_sz - pix.w as i32) / 2,
            hy + (node_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let lbl_y = hy + node_sz + sc(5.0, scale);
    let lbl_asc = text
        .layout_line("Ag", 10.5, scale, FontRole::UiRegular)
        .ascent_phys;
    let pc_lbl_w = text
        .layout_line("This PC", 10.5, scale, FontRole::UiRegular)
        .width_phys;
    draw::draw_text_clipped(
        surf,
        text,
        pc_x + (node_sz - pc_lbl_w) / 2,
        lbl_y + lbl_asc,
        pc_x + node_sz + sc(16.0, scale),
        clip_top,
        clip_bot,
        "This PC",
        10.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Line 1: PC -> Adapter
    let l1_x = pc_x + node_sz + line_gap;
    draw::draw_connection_line(
        surf,
        l1_x,
        node_cy,
        line_w,
        line1_active,
        line1_col,
        pal.card,
        scale,
        clip_top,
        clip_bot,
    );

    // Node 2: Adapter
    let mid_x = l1_x + line_w + line_gap;
    let mid_y = hy + (node_sz - mid_node_sz) / 2;
    let mid_bg = if line1_active {
        mix_rgb(pal.card2, line1_col, if pal.light { 0.10 } else { 0.16 })
    } else {
        pal.card2
    };
    let mid_bdr = if line1_active {
        mix_rgb(pal.border, line1_col, 0.55)
    } else {
        pal.border
    };
    let mid_r = ModernTokens::radius_px(10, mid_node_sz, mid_node_sz, scale);
    draw::fill_rounded_rect_clipped(
        surf, mid_x, mid_y, mid_node_sz, mid_node_sz, mid_r, clip_top, clip_bot, mid_bg,
    );
    draw::stroke_rounded_rect_clipped(
        surf, mid_x, mid_y, mid_node_sz, mid_node_sz, mid_r, bw, clip_top, clip_bot, mid_bdr,
    );
    let mid_slot = icons::link_slot(
        if st.snap.running {
            primary.as_ref()
        } else {
            None
        },
        Some(st.snap.connectivity),
    );
    let mid_ic_col = if line1_active {
        ensure_visible_on_bg(line1_col, mid_bg, 3.5)
    } else {
        pal.text_dim
    };
    if let Some(pix) = icons_cache.get(&mid_slot, sc(22.0, scale) as u32, mid_ic_col) {
        draw::blit_icon_clipped(
            surf,
            mid_x + (mid_node_sz - pix.w as i32) / 2,
            mid_y + (mid_node_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let mid_lbl = primary
        .as_ref()
        .map(|d| K::kind_word(&d.kind))
        .unwrap_or_else(|| "Adapter".to_string());
    let mid_lbl_w = text
        .layout_line(&mid_lbl, 10.5, scale, FontRole::UiRegular)
        .width_phys;
    draw::draw_text_clipped(
        surf,
        text,
        mid_x + (mid_node_sz - mid_lbl_w) / 2,
        lbl_y + lbl_asc,
        mid_x + mid_node_sz + sc(26.0, scale),
        clip_top,
        clip_bot,
        &mid_lbl,
        10.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Line 2: Adapter -> Internet
    let l2_x = mid_x + mid_node_sz + line_gap;
    draw::draw_connection_line(
        surf,
        l2_x,
        node_cy,
        line_w,
        line2_active,
        line2_col,
        pal.card,
        scale,
        clip_top,
        clip_bot,
    );

    // Node 3: Internet
    let net_x = l2_x + line_w + line_gap;
    let net_bg = if inet {
        pal.green_bg
    } else if primary.is_some() && st.snap.connectivity != K::CONN_FULL {
        pal.yellow_bg
    } else {
        pal.card2
    };
    let net_bdr = if inet {
        pal.green_line
    } else if primary.is_some() && st.snap.connectivity != K::CONN_FULL {
        pal.yellow_line
    } else {
        pal.border
    };
    draw::fill_rounded_rect_clipped(
        surf, net_x, hy, node_sz, node_sz, tile_r, clip_top, clip_bot, net_bg,
    );
    draw::stroke_rounded_rect_clipped(
        surf, net_x, hy, node_sz, node_sz, tile_r, bw, clip_top, clip_bot, net_bdr,
    );
    let globe_slot = if inet {
        "network.status-internet"
    } else {
        "network.status-no-internet"
    };
    let globe_col = if inet {
        ensure_visible_on_bg(pal.green, net_bg, 3.5)
    } else if primary.is_some() {
        ensure_visible_on_bg(pal.yellow, net_bg, 3.5)
    } else {
        pal.text_dim
    };
    if let Some(pix) = icons_cache.get(globe_slot, sc(24.0, scale) as u32, globe_col) {
        draw::blit_icon_clipped(
            surf,
            net_x + (node_sz - pix.w as i32) / 2,
            hy + (node_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let net_lbl_w = text
        .layout_line("Internet", 10.5, scale, FontRole::UiRegular)
        .width_phys;
    draw::draw_text_clipped(
        surf,
        text,
        net_x + (node_sz - net_lbl_w) / 2,
        lbl_y + lbl_asc,
        net_x + node_sz + sc(18.0, scale),
        clip_top,
        clip_bot,
        "Internet",
        10.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    hy += diag_h + sc(10.0, scale);

    // Headline + Subtitle inside Hero Card
    draw::draw_text_clipped(
        surf,
        text,
        x + pad,
        hy + big_lay.ascent_phys,
        x + w - pad,
        clip_top,
        clip_bot,
        state_txt,
        16.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    hy += big_lay.line_height_phys + sc(4.0, scale);
    hy = draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        hy,
        inner_w,
        clip_top,
        clip_bot,
        sub_txt,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Active connection info strip + full-pill primary/secondary buttons inside Hero Card
    if let Some(ref d) = primary {
        hy += sc(12.0, scale);
        let strip_r = Rect::new(x + pad, hy, inner_w, strip_h);
        let strip_hov = is_hovered_clipped(st, strip_r, clip_top, clip_bot);
        let s_bg = if strip_hov { pal.tok.hover } else { pal.card2 };
        let s_rad = ModernTokens::radius_px(pal.tok.r_tile, strip_r.w, strip_r.h, scale);
        draw::fill_rounded_rect_clipped(
            surf, strip_r.x, strip_r.y, strip_r.w, strip_r.h, s_rad, clip_top, clip_bot, s_bg,
        );
        draw::stroke_rounded_rect_clipped(
            surf,
            strip_r.x,
            strip_r.y,
            strip_r.w,
            strip_r.h,
            s_rad,
            bw,
            clip_top,
            clip_bot,
            pal.border,
        );

        let c_slot = icons::adapter_slot(d, Some(st.snap.connectivity));
        let ic_col = ensure_visible_on_bg(pal.accent, s_bg, 3.5);
        if let Some(pix) = icons_cache.get(c_slot, sc(24.0, scale) as u32, ic_col) {
            draw::blit_icon_clipped(
                surf,
                strip_r.x + sc(14.0, scale),
                strip_r.y + (strip_h - pix.h as i32) / 2,
                clip_top,
                clip_bot,
                pix,
            );
        }

        let tx = strip_r.x + sc(48.0, scale);
        let conn_name = if d.connection_id.is_empty() {
            d.iface.as_str()
        } else {
            d.connection_id.as_str()
        };
        let kind_w = K::kind_word(&d.kind);
        let name_lay = text.layout_line(conn_name, 13.0, scale, FontRole::UiBold);
        let ty0 = strip_r.y + sc(9.0, scale);
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            ty0 + name_lay.ascent_phys,
            strip_r.x + strip_r.w - sc(90.0, scale),
            clip_top,
            clip_bot,
            conn_name,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // Kind badge vertically centered with connection name
        let kw = draw::measure_status_pill_w(text, &kind_w, false, scale);
        let kh = sc(20.0, scale);
        let kr = Rect::new(
            (tx + name_lay.width_phys + sc(10.0, scale)).min(strip_r.x + strip_r.w - kw - sc(12.0, scale)),
            ty0 + (name_lay.line_height_phys - kh) / 2,
            kw,
            kh,
        );
        draw::draw_status_pill(
            surf,
            text,
            kr,
            &kind_w,
            pal.tok.accent_soft,
            mix_rgb(pal.border, pal.accent, 0.40),
            ensure_visible_on_bg(pal.accent, pal.tok.accent_soft, 3.5),
            None,
            scale,
            clip_top,
            clip_bot,
        );

        // Metadata line: Speed · IP · Data used
        let mut meta = Vec::new();
        let sp = model::speed_text(d.speed);
        if !sp.is_empty() {
            meta.push(sp);
        }
        let ip = model::local_ip(&st.snap);
        if !ip.is_empty() {
            meta.push(ip.clone());
        }
        let used = d.stats.rx_bytes.unwrap_or(0) + d.stats.tx_bytes.unwrap_or(0);
        meta.push(format!("{} used", model::format_bytes(used)));
        let meta_txt = meta.join("  ·  ");
        let meta_elided = text.elide_right(
            &meta_txt,
            strip_r.w - sc(64.0, scale),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        let meta_lay = text.layout_line(&meta_elided, 11.5, scale, FontRole::UiRegular);
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            ty0 + name_lay.line_height_phys + sc(4.0, scale) + meta_lay.ascent_phys,
            strip_r.x + strip_r.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            &meta_elided,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        if d.connection.is_some() {
            push_hit_clipped(
                st,
                strip_r,
                clip_top,
                clip_bot,
                HitAction::OpenPrimaryProps,
                CursorKind::Pointer,
            );
        }

        hy += strip_h + sc(12.0, scale);

        // Action Buttons (Full-pill 999 lpx): Properties (primary) + Copy local IP (secondary)
        let p_w = pill_btn_width(text, "Properties", 104.0, scale);
        let p_rect = Rect::new(x + pad, hy, p_w, btn_h);
        draw::draw_button(
            surf,
            text,
            p_rect,
            "Properties",
            d.connection.is_some(),
            is_hovered_clipped(st, p_rect, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if d.connection.is_some() {
            push_hit_clipped(
                st,
                p_rect,
                clip_top,
                clip_bot,
                HitAction::OpenPrimaryProps,
                CursorKind::Pointer,
            );
        }

        if !ip.is_empty() {
            let c_w = pill_btn_width(text, "Copy local IP", 122.0, scale);
            let c_rect = Rect::new(p_rect.x + p_rect.w + sc(10.0, scale), hy, c_w, btn_h);
            draw::draw_button(
                surf,
                text,
                c_rect,
                "Copy local IP",
                true,
                is_hovered_clipped(st, c_rect, clip_top, clip_bot),
                false,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            push_hit_clipped(
                st,
                c_rect,
                clip_top,
                clip_bot,
                HitAction::CopyLocalIp,
                CursorKind::Pointer,
            );

            if !st.ip_copied_note.is_empty() {
                let lay = text.layout_line(&st.ip_copied_note, 11.5, scale, FontRole::UiBold);
                draw::draw_text_clipped(
                    surf,
                    text,
                    c_rect.x + c_rect.w + sc(12.0, scale),
                    hy + (btn_h + lay.ascent_phys - lay.descent_phys) / 2,
                    x + w - pad,
                    clip_top,
                    clip_bot,
                    &st.ip_copied_note,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    ensure_visible_on_bg(pal.green, pal.card, 4.5),
                );
            }
        }
    }

    y += hero_h + sc(16.0, scale);

    // Elevated "Change your network settings" Card with 4 interactive chevron rows
    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Change your network settings",
        scale,
        pal,
    );

    let row_h = sc(54.0, scale);
    let settings_card = Rect::new(x, y, w, row_h * 4);
    draw::draw_card_clipped(surf, settings_card, clip_top, clip_bot, scale, &pal.tok);

    let nm_on = st.snap.running;
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.nav-ethernet",
        None,
        "Change adapter options",
        "View network adapters and change connection settings.",
        true,
        true,
        HitAction::OpenAdapters,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y + row_h,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.tool-status",
        None,
        "View hardware and connection properties",
        "Inspect IP addresses, MAC addresses, DNS servers, and driver info.",
        true,
        true,
        HitAction::OpenOverview,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y + row_h * 2,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.tool-diagnose",
        None,
        "Network troubleshooter",
        "Find and explain network problems (checks only, nothing is changed).",
        nm_on,
        true,
        HitAction::OpenDiagnosePrimary,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y + row_h * 3,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.warning",
        Some(pal.red),
        "Network reset",
        "Delete every saved connection and start fresh (with a saved copy and a way back).",
        nm_on,
        false,
        HitAction::OpenReset,
    );

    y + settings_card.h
}

#[allow(clippy::too_many_arguments)]
fn render_page_ethernet(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Ethernet",
        "Wired adapters, metered status, and IP settings",
        scale,
        pal,
    );

    let detail_dev = st
        .eth_detail_iface
        .as_deref()
        .and_then(|iface| model::find_device(&st.snap, iface))
        .cloned();

    let btn_h = sc(30.0, scale);
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);

    if let Some(d) = detail_dev {
        let back_w = pill_btn_width(text, "‹ All Ethernet adapters", 168.0, scale);
        let back_r = Rect::new(x, y, back_w, sc(28.0, scale));
        draw::draw_button(
            surf,
            text,
            back_r,
            "‹ All Ethernet adapters",
            true,
            is_hovered_clipped(st, back_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(st, back_r, clip_top, clip_bot, HitAction::EthBack, CursorKind::Pointer);
        y += back_r.h + sc(14.0, scale);

        let prof_path = model::profile_for_device(&st.snap, &d);
        let prof = prof_path
            .as_deref()
            .and_then(|p| model::find_profile(&st.snap, p))
            .cloned();
        let title = if !d.connection_id.is_empty() {
            d.connection_id.clone()
        } else if let Some(ref p) = prof {
            p.id.clone()
        } else {
            d.iface.clone()
        };
        y = draw_section_title(surf, text, x, y, w, clip_top, clip_bot, &title, scale, pal);

        // Card 1: Metered connection
        let met_desc = "If you have a limited data plan and want more control over data usage, make this connection a metered network.";
        let met_desc_h =
            draw::measure_wrapped_height(text, met_desc, inner_w, 12.0, scale, FontRole::UiRegular);
        let met_card_h = pad + sc(24.0, scale) + met_desc_h + sc(10.0, scale) + sc(26.0, scale) + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, met_card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut cy = draw_section_title(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            "Metered connection",
            scale,
            pal,
        );
        cy = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            cy,
            inner_w,
            clip_top,
            clip_bot,
            met_desc,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += sc(10.0, scale);
        let ro = st.gate.is_some() || prof.is_none();
        let metered_on = prof
            .as_ref()
            .map(|p| matches!(p.metered, K::METERED_YES | K::METERED_GUESS_YES))
            .unwrap_or(false);
        let sw_r = draw::draw_switch(
            surf,
            text,
            x + pad,
            cy,
            metered_on,
            !ro,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                sw_r,
                clip_top,
                clip_bot,
                HitAction::EthToggleMetered(d.iface.clone()),
                CursorKind::Pointer,
            );
        }
        y += met_card_h + sc(14.0, scale);

        // Card 2: IP settings
        let ip_summary = if let Some(ref p) = prof {
            let (a4, d4) = ipconf::summary(&p.ipv4, 4);
            let (a6, _) = ipconf::summary(&p.ipv6, 6);
            format!(
                "IPv4 assignment: {a4}\nIPv4 DNS server assignment: {d4}\nIPv6 assignment: {a6}"
            )
        } else {
            "No connection profile for this adapter.".to_string()
        };
        let ip_sum_h = draw::measure_wrapped_height(
            text,
            &ip_summary,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let ip_card_h = pad + sc(24.0, scale) + ip_sum_h + sc(12.0, scale) + btn_h + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, ip_card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut iy = draw_section_title(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            "IP settings",
            scale,
            pal,
        );
        iy = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            iy,
            inner_w,
            clip_top,
            clip_bot,
            &ip_summary,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        iy += sc(12.0, scale);
        let e4_w = pill_btn_width(text, "Edit IPv4…", 104.0, scale);
        let e6_w = pill_btn_width(text, "Edit IPv6…", 104.0, scale);
        let e4_r = Rect::new(x + pad, iy, e4_w, btn_h);
        let e6_r = Rect::new(e4_r.x + e4_r.w + sc(10.0, scale), iy, e6_w, btn_h);
        draw::draw_button(
            surf,
            text,
            e4_r,
            "Edit IPv4…",
            prof.is_some(),
            is_hovered_clipped(st, e4_r, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        draw::draw_button(
            surf,
            text,
            e6_r,
            "Edit IPv6…",
            prof.is_some(),
            is_hovered_clipped(st, e6_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if let Some(ref pp) = prof_path {
            push_hit_clipped(
                st,
                e4_r,
                clip_top,
                clip_bot,
                HitAction::EthEditIp(pp.clone(), 4),
                CursorKind::Pointer,
            );
            push_hit_clipped(
                st,
                e6_r,
                clip_top,
                clip_bot,
                HitAction::EthEditIp(pp.clone(), 6),
                CursorKind::Pointer,
            );
        }
        y += ip_card_h + sc(14.0, scale);

        // Card 3: Adapter Properties
        let props_txt = model::adapter_properties(&d);
        let props_h = draw::measure_wrapped_height(
            text,
            &props_txt,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let p_card_h = pad + sc(24.0, scale) + props_h + sc(14.0, scale) + btn_h + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, p_card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut py = draw_section_title(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            "Properties",
            scale,
            pal,
        );
        py = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            &props_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        py += sc(14.0, scale);

        let copy_r = Rect::new(x + pad, py, pill_btn_width(text, "Copy", 84.0, scale), btn_h);
        draw::draw_button(
            surf,
            text,
            copy_r,
            "Copy",
            true,
            is_hovered_clipped(st, copy_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(
            st,
            copy_r,
            clip_top,
            clip_bot,
            HitAction::EthCopyProps(d.iface.clone()),
            CursorKind::Pointer,
        );

        let ip = model::device_ip(&d);
        let copy_ip_lbl = if ip.is_empty() {
            "Copy local IP".to_string()
        } else {
            format!("Copy local IP ({ip})")
        };
        let cip_w = pill_btn_width(text, &copy_ip_lbl, 118.0, scale);
        let cip_r = Rect::new(copy_r.x + copy_r.w + sc(8.0, scale), py, cip_w, btn_h);
        draw::draw_button(
            surf,
            text,
            cip_r,
            &copy_ip_lbl,
            !ip.is_empty(),
            is_hovered_clipped(st, cip_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ip.is_empty() {
            push_hit_clipped(
                st,
                cip_r,
                clip_top,
                clip_bot,
                HitAction::EthCopyIp(d.iface.clone()),
                CursorKind::Pointer,
            );
        }

        let adv_w = pill_btn_width(text, "Advanced properties…", 156.0, scale);
        let adv_r = Rect::new(cip_r.x + cip_r.w + sc(8.0, scale), py, adv_w, btn_h);
        draw::draw_button(
            surf,
            text,
            adv_r,
            "Advanced properties…",
            prof.is_some(),
            is_hovered_clipped(st, adv_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if let Some(ref pp) = prof_path {
            push_hit_clipped(
                st,
                adv_r,
                clip_top,
                clip_bot,
                HitAction::EthAdvancedProps(pp.clone()),
                CursorKind::Pointer,
            );
        }
        return y + p_card_h;
    }

    // List of Ethernet adapters as elevated 12 lpx cards
    let eths: Vec<_> = st
        .snap
        .devices
        .iter()
        .filter(|d| d.kind == "ethernet")
        .cloned()
        .collect();
    if eths.is_empty() {
        let empty_h = sc(68.0, scale);
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, empty_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + sc(22.0, scale),
            inner_w,
            clip_top,
            clip_bot,
            "No Ethernet adapter was found on this computer.",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        y += empty_h + sc(16.0, scale);
    } else {
        let card_h = sc(68.0, scale);
        let ic_sz = sc(24.0, scale) as u32;
        for d in &eths {
            let r = Rect::new(x, y, w, card_h);
            let hov = is_hovered_clipped(st, r, clip_top, clip_bot);
            if hov {
                draw::draw_card_tinted_clipped(
                    surf,
                    r,
                    pal.tok.hover,
                    pal.border_strong,
                    clip_top,
                    clip_bot,
                    scale,
                    &pal.tok,
                );
            } else {
                draw::draw_card_clipped(surf, r, clip_top, clip_bot, scale, &pal.tok);
            }

            let connected = d.state == K::ACTIVATED;
            let well_sz = sc(40.0, scale);
            let well_x = r.x + sc(14.0, scale);
            let well_y = r.y + (card_h - well_sz) / 2;
            let well_r = ModernTokens::radius_px(10, well_sz, well_sz, scale);
            let well_bg = if connected {
                pal.green_bg
            } else {
                pal.card2
            };
            draw::fill_rounded_rect_clipped(
                surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
            );
            let slot = icons::adapter_slot(d, None);
            let ic_col = if connected {
                ensure_visible_on_bg(pal.green, well_bg, 3.5)
            } else {
                pal.text_dim
            };
            if let Some(pix) = icons_cache.get(slot, ic_sz, ic_col) {
                draw::blit_icon_clipped(
                    surf,
                    well_x + (well_sz - pix.w as i32) / 2,
                    well_y + (well_sz - pix.h as i32) / 2,
                    clip_top,
                    clip_bot,
                    pix,
                );
            }

            let name = model::tile_name(&st.snap, d);
            let sub = if connected {
                let sp = model::speed_text(d.speed);
                let ip = model::device_ip(d);
                let mut parts = vec!["Connected".to_string()];
                if !sp.is_empty() {
                    parts.push(sp);
                }
                if !ip.is_empty() {
                    parts.push(ip);
                }
                parts.join("  ·  ")
            } else {
                format!("{}  ·  {}", model::device_state_text(d), d.iface)
            };

            let tx = well_x + well_sz + sc(14.0, scale);
            let chev_x = r.x + r.w - sc(20.0, scale);
            let badge_lbl = if connected { "Connected" } else { "Disconnected" };
            let bw = draw::measure_status_pill_w(text, badge_lbl, true, scale);
            let bh = sc(24.0, scale);
            let br = Rect::new(chev_x - sc(18.0, scale) - bw, r.y + (card_h - bh) / 2, bw, bh);
            if connected {
                draw::draw_status_pill(
                    surf,
                    text,
                    br,
                    badge_lbl,
                    pal.green_bg,
                    pal.green_line,
                    ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
                    Some(pal.green),
                    scale,
                    clip_top,
                    clip_bot,
                );
            } else {
                draw::draw_status_pill(
                    surf,
                    text,
                    br,
                    badge_lbl,
                    pal.card2,
                    pal.border,
                    pal.text_dim,
                    Some(pal.text_dim),
                    scale,
                    clip_top,
                    clip_bot,
                );
            }

            let max_tx = br.x - sc(12.0, scale);
            let avail_w = (max_tx - tx).max(40);
            let n_elided = text.elide_right(&name, avail_w, 13.0, scale, FontRole::UiBold);
            let s_elided = text.elide_right(&sub, avail_w, 11.5, scale, FontRole::UiRegular);
            let n_lay = text.layout_line(&n_elided, 13.0, scale, FontRole::UiBold);
            let s_lay = text.layout_line(&s_elided, 11.5, scale, FontRole::UiRegular);
            let block_h = n_lay.line_height_phys + sc(3.0, scale) + s_lay.line_height_phys;
            let ty = r.y + (card_h - block_h) / 2;
            draw::draw_text_clipped(
                surf,
                text,
                tx,
                ty + n_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &n_elided,
                13.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw::draw_text_clipped(
                surf,
                text,
                tx,
                ty + n_lay.line_height_phys + sc(3.0, scale) + s_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &s_elided,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            draw::draw_chevron_right(
                surf,
                chev_x,
                r.y + card_h / 2,
                sc(13.0, scale),
                scale,
                clip_top,
                clip_bot,
                if hov { pal.text } else { pal.text_dim },
            );
            push_hit_clipped(
                st,
                r,
                clip_top,
                clip_bot,
                HitAction::EthSelect(d.iface.clone()),
                CursorKind::Pointer,
            );
            y += card_h + sc(10.0, scale);
        }
        y += sc(6.0, scale);
    }

    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Related settings",
        scale,
        pal,
    );
    let rel_h = sc(56.0, scale);
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, rel_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y,
        w,
        rel_h,
        clip_top,
        clip_bot,
        "network.nav-ethernet",
        None,
        "Change adapter options",
        "Open Network Connections to enable, disable, rename, or inspect adapters.",
        true,
        false,
        HitAction::OpenAdapters,
    );
    y + rel_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_wifi(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Wi-Fi",
        "Wireless networks, power saving, and regulatory region",
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let btn_h = sc(30.0, scale);

    let wifi_dev = st.snap.devices.iter().find(|d| d.kind == "wifi").cloned();
    let Some(d) = wifi_dev else {
        let card_h = sc(78.0, scale);
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + sc(26.0, scale),
            inner_w,
            clip_top,
            clip_bot,
            "No Wi-Fi adapter was found on this computer.",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        y += card_h + sc(12.0, scale);
        if st.snap.profiles.iter().any(|p| p.kind == "wifi") {
            let kr = Rect::new(
                x,
                y,
                pill_btn_width(text, "Manage known networks", 172.0, scale),
                btn_h,
            );
            draw::draw_button(
                surf,
                text,
                kr,
                "Manage known networks",
                true,
                is_hovered_clipped(st, kr, clip_top, clip_bot),
                false,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            push_hit_clipped(st, kr, clip_top, clip_bot, HitAction::WifiOpenKnown, CursorKind::Pointer);
            y += kr.h;
        }
        return y;
    };

    // Master Wi-Fi radio card
    let hw_note = if !st.snap.wireless.hardware {
        "The Wi-Fi radio is turned off by a switch or key on the computer."
    } else {
        "Connect to nearby wireless networks and manage saved credentials."
    };
    let note_h =
        draw::measure_wrapped_height(text, hw_note, inner_w - sc(110.0, scale), 11.5, scale, FontRole::UiRegular);
    let radio_h = (pad * 2 + sc(22.0, scale) + note_h).max(sc(68.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, radio_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let t_lay = text.layout_line("Wi-Fi radio", 13.5, scale, FontRole::UiBold);
    draw::draw_text_clipped(
        surf,
        text,
        x + pad,
        y + pad + t_lay.ascent_phys,
        x + w - sc(120.0, scale),
        clip_top,
        clip_bot,
        "Wi-Fi radio",
        13.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        y + pad + t_lay.line_height_phys + sc(3.0, scale),
        inner_w - sc(110.0, scale),
        clip_top,
        clip_bot,
        hw_note,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let sw_enabled = st.gate.is_none() && st.snap.wireless.hardware;
    let sw_x = x + w - pad - sc(82.0, scale);
    let sw_y = y + (radio_h - sc(26.0, scale)) / 2;
    let sw_r = draw::draw_switch(
        surf,
        text,
        sw_x,
        sw_y,
        st.snap.wireless.enabled,
        sw_enabled,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if sw_enabled {
        push_hit_clipped(
            st,
            sw_r,
            clip_top,
            clip_bot,
            HitAction::WifiToggleSwitch,
            CursorKind::Pointer,
        );
    }
    y += radio_h + sc(16.0, scale);

    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Available networks",
        scale,
        pal,
    );

    // Wi-Fi list inside elevated 12 lpx card
    let box_y = y;
    let row_h = sc(50.0, scale);
    let mut inner_y = y + sc(6.0, scale);
    let ic_sz = sc(22.0, scale) as u32;

    let mut total_list_h = sc(12.0, scale);
    for net in &d.networks {
        total_list_h += row_h;
        if st.wifi_expanded_ssid.as_deref() == Some(net.ssid.as_str()) {
            total_list_h += sc(86.0, scale);
        }
    }
    total_list_h += row_h; // Hidden network row
    if st.wifi_expanded_ssid.as_deref() == Some("__hidden__") {
        total_list_h += sc(108.0, scale);
    }

    draw::draw_card_clipped(
        surf,
        Rect::new(x, box_y, w, total_list_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );

    let row_inset = sc(6.0, scale);
    for net in &d.networks {
        let expanded = st.wifi_expanded_ssid.as_deref() == Some(net.ssid.as_str());
        let r = Rect::new(x + row_inset, inner_y, w - 2 * row_inset, row_h);
        let rr = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
        if expanded {
            draw::fill_rounded_rect_clipped(
                surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.tile_sel,
            );
        } else if is_hovered_clipped(st, r, clip_top, clip_bot) {
            draw::fill_rounded_rect_clipped(
                surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.hover_list,
            );
        }
        let slot = icons::wifi_slot(net.bars, &net.security);
        let ic_col = if net.connected || expanded {
            ensure_visible_on_bg(pal.accent, if expanded { pal.tile_sel } else { pal.card }, 3.5)
        } else {
            pal.text
        };
        if let Some(pix) = icons_cache.get(&slot, ic_sz, ic_col) {
            draw::blit_icon_clipped(
                surf,
                r.x + sc(12.0, scale),
                r.y + (row_h - pix.h as i32) / 2,
                clip_top,
                clip_bot,
                pix,
            );
        }
        let mut parts = Vec::new();
        if net.connected {
            parts.push("Connected".to_string());
        }
        parts.push(K::security_word(&net.security).to_string());
        if !net.band.is_empty() {
            parts.push(net.band.clone());
        }
        let sub = parts.join(" · ");
        let tx = r.x + sc(44.0, scale);
        let n_lay = text.layout_line(&net.ssid, 12.6, scale, FontRole::UiBold);
        let s_lay = text.layout_line(&sub, 11.4, scale, FontRole::UiRegular);
        let top_y = r.y + (row_h - (n_lay.line_height_phys + sc(2.0, scale) + s_lay.line_height_phys)) / 2;
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + n_lay.ascent_phys,
            r.x + r.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            &net.ssid,
            12.6,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + n_lay.line_height_phys + sc(2.0, scale) + s_lay.ascent_phys,
            r.x + r.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            &sub,
            11.4,
            scale,
            FontRole::UiRegular,
            if net.connected {
                ensure_visible_on_bg(pal.green, pal.card, 4.5)
            } else {
                pal.text_dim
            },
        );
        push_hit_clipped(
            st,
            r,
            clip_top,
            clip_bot,
            HitAction::WifiSelectRow(net.ssid.clone()),
            CursorKind::Pointer,
        );
        inner_y += row_h;

        if expanded {
            let ex_x = x + sc(48.0, scale);
            if net.connected {
                let disc_r = Rect::new(
                    ex_x,
                    inner_y + sc(10.0, scale),
                    pill_btn_width(text, "Disconnect", 110.0, scale),
                    btn_h,
                );
                draw::draw_button(
                    surf,
                    text,
                    disc_r,
                    "Disconnect",
                    st.gate.is_none(),
                    is_hovered_clipped(st, disc_r, clip_top, clip_bot),
                    false,
                    scale,
                    clip_top,
                    clip_bot,
                    pal,
                );
                if st.gate.is_none() {
                    push_hit_clipped(
                        st,
                        disc_r,
                        clip_top,
                        clip_bot,
                        HitAction::WifiDisconnect(d.path.clone()),
                        CursorKind::Pointer,
                    );
                }
            } else {
                let cb_r = draw::draw_checkbox(
                    surf,
                    text,
                    ex_x,
                    inner_y + sc(6.0, scale),
                    "Connect automatically",
                    st.wifi_auto_connect,
                    true,
                    scale,
                    clip_top,
                    clip_bot,
                    pal,
                );
                push_hit_clipped(
                    st,
                    cb_r,
                    clip_top,
                    clip_bot,
                    HitAction::WifiToggleAutoConnect,
                    CursorKind::Pointer,
                );

                let need_key = wifi::needs_key(&net.security) && net.saved.is_none();
                let mut bx = ex_x;
                let by = inner_y + sc(38.0, scale);
                if need_key {
                    let kf_r = Rect::new(bx, by, sc(210.0, scale), btn_h);
                    draw::draw_text_field(
                        surf,
                        text,
                        kf_r,
                        &st.wifi_key_input,
                        "Network security key",
                        st.focused_field == Some(FieldId::WifiKey),
                        st.gate.is_none(),
                        !st.wifi_error.is_empty(),
                        !st.wifi_show_key,
                        scale,
                        clip_top,
                        clip_bot,
                        pal,
                    );
                    push_hit_clipped(
                        st,
                        kf_r,
                        clip_top,
                        clip_bot,
                        HitAction::FocusField(FieldId::WifiKey),
                        CursorKind::Text,
                    );
                    let eye_r = Rect::new(kf_r.x + kf_r.w + sc(6.0, scale), by, sc(32.0, scale), btn_h);
                    draw::draw_button(
                        surf,
                        text,
                        eye_r,
                        "",
                        true,
                        is_hovered_clipped(st, eye_r, clip_top, clip_bot),
                        false,
                        scale,
                        clip_top,
                        clip_bot,
                        pal,
                    );
                    if let Some(pix) =
                        icons_cache.get("network.show-key", sc(16.0, scale) as u32, pal.text)
                    {
                        draw::blit_icon_clipped(
                            surf,
                            eye_r.x + (eye_r.w - pix.w as i32) / 2,
                            eye_r.y + (eye_r.h - pix.h as i32) / 2,
                            clip_top,
                            clip_bot,
                            pix,
                        );
                    }
                    push_hit_clipped(
                        st,
                        eye_r,
                        clip_top,
                        clip_bot,
                        HitAction::WifiToggleShowKey,
                        CursorKind::Pointer,
                    );
                    bx = eye_r.x + eye_r.w + sc(8.0, scale);
                }
                let conn_r =
                    Rect::new(bx, by, pill_btn_width(text, "Connect", 98.0, scale), btn_h);
                draw::draw_button(
                    surf,
                    text,
                    conn_r,
                    "Connect",
                    st.gate.is_none(),
                    is_hovered_clipped(st, conn_r, clip_top, clip_bot),
                    true,
                    scale,
                    clip_top,
                    clip_bot,
                    pal,
                );
                if st.gate.is_none() {
                    push_hit_clipped(
                        st,
                        conn_r,
                        clip_top,
                        clip_bot,
                        HitAction::WifiConnect(net.ssid.clone()),
                        CursorKind::Pointer,
                    );
                }
            }
            inner_y += sc(86.0, scale);
        }
    }

    // Hidden network row
    let hr = Rect::new(x + row_inset, inner_y, w - 2 * row_inset, row_h);
    let h_exp = st.wifi_expanded_ssid.as_deref() == Some("__hidden__");
    let h_rr = ModernTokens::radius_px(pal.tok.r_tile, hr.w, hr.h, scale);
    if h_exp {
        draw::fill_rounded_rect_clipped(
            surf, hr.x, hr.y, hr.w, hr.h, h_rr, clip_top, clip_bot, pal.tile_sel,
        );
    } else if is_hovered_clipped(st, hr, clip_top, clip_bot) {
        draw::fill_rounded_rect_clipped(
            surf, hr.x, hr.y, hr.w, hr.h, h_rr, clip_top, clip_bot, pal.hover_list,
        );
    }
    if let Some(pix) = icons_cache.get("network.wifi-hidden", ic_sz, pal.text_dim) {
        draw::blit_icon_clipped(
            surf,
            hr.x + sc(12.0, scale),
            hr.y + (row_h - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let hn_lay = text.layout_line("Hidden network", 12.6, scale, FontRole::UiBold);
    let hs_lay = text.layout_line("A network that does not show its name", 11.4, scale, FontRole::UiRegular);
    let h_top = hr.y + (row_h - (hn_lay.line_height_phys + sc(2.0, scale) + hs_lay.line_height_phys)) / 2;
    draw::draw_text_clipped(
        surf,
        text,
        hr.x + sc(44.0, scale),
        h_top + hn_lay.ascent_phys,
        hr.x + hr.w - sc(12.0, scale),
        clip_top,
        clip_bot,
        "Hidden network",
        12.6,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw::draw_text_clipped(
        surf,
        text,
        hr.x + sc(44.0, scale),
        h_top + hn_lay.line_height_phys + sc(2.0, scale) + hs_lay.ascent_phys,
        hr.x + hr.w - sc(12.0, scale),
        clip_top,
        clip_bot,
        "A network that does not show its name",
        11.4,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    push_hit_clipped(
        st,
        hr,
        clip_top,
        clip_bot,
        HitAction::WifiSelectRow("__hidden__".to_string()),
        CursorKind::Pointer,
    );
    inner_y += row_h;

    if h_exp {
        let ex_x = x + sc(48.0, scale);
        let sf = Rect::new(ex_x, inner_y + sc(8.0, scale), sc(230.0, scale), btn_h);
        draw::draw_text_field(
            surf,
            text,
            sf,
            &st.wifi_hidden_ssid,
            "Network name (SSID)",
            st.focused_field == Some(FieldId::WifiHiddenSsid),
            st.gate.is_none(),
            false,
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(
            st,
            sf,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::WifiHiddenSsid),
            CursorKind::Text,
        );
        let hsec_lbl = wifi::HIDDEN_SECURITY
            .get(st.wifi_hidden_sec_idx)
            .map(|(_, l)| *l)
            .unwrap_or("WPA2-Personal");
        let hsec_r = Rect::new(
            ex_x + sc(238.0, scale),
            inner_y + sc(8.0, scale),
            sc(148.0, scale),
            btn_h,
        );
        draw::draw_dropdown(
            surf,
            text,
            hsec_r,
            hsec_lbl,
            st.gate.is_none(),
            is_hovered_clipped(st, hsec_r, clip_top, clip_bot),
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if st.gate.is_none() {
            push_hit_clipped(
                st,
                hsec_r,
                clip_top,
                clip_bot,
                HitAction::WifiCycleHiddenSec,
                CursorKind::Pointer,
            );
        }
        let kf = Rect::new(ex_x, inner_y + sc(46.0, scale), sc(230.0, scale), btn_h);
        draw::draw_text_field(
            surf,
            text,
            kf,
            &st.wifi_key_input,
            "Security key (optional)",
            st.focused_field == Some(FieldId::WifiKey),
            st.gate.is_none(),
            false,
            !st.wifi_show_key,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(
            st,
            kf,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::WifiKey),
            CursorKind::Text,
        );
        let cb = Rect::new(
            ex_x + sc(238.0, scale),
            inner_y + sc(46.0, scale),
            pill_btn_width(text, "Connect", 98.0, scale),
            btn_h,
        );
        draw::draw_button(
            surf,
            text,
            cb,
            "Connect",
            st.gate.is_none(),
            is_hovered_clipped(st, cb, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if st.gate.is_none() {
            push_hit_clipped(
                st,
                cb,
                clip_top,
                clip_bot,
                HitAction::WifiHiddenConnect,
                CursorKind::Pointer,
            );
        }
    }

    y = box_y + total_list_h + sc(12.0, scale);

    // Quick action pills
    let b1 = Rect::new(x, y, pill_btn_width(text, "Manage known networks", 168.0, scale), btn_h);
    let b2 = Rect::new(
        b1.x + b1.w + sc(8.0, scale),
        y,
        pill_btn_width(text, "Hidden network…", 132.0, scale),
        btn_h,
    );
    let b3 = Rect::new(
        b2.x + b2.w + sc(8.0, scale),
        y,
        pill_btn_width(text, "Hardware properties", 148.0, scale),
        btn_h,
    );
    draw::draw_button(
        surf, text, b1, "Manage known networks", true, is_hovered_clipped(st, b1, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, b2, "Hidden network…", true, is_hovered_clipped(st, b2, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, b3, "Hardware properties", true, is_hovered_clipped(st, b3, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, b1, clip_top, clip_bot, HitAction::WifiOpenKnown, CursorKind::Pointer);
    push_hit_clipped(
        st,
        b2,
        clip_top,
        clip_bot,
        HitAction::WifiSelectRow("__hidden__".to_string()),
        CursorKind::Pointer,
    );
    push_hit_clipped(st, b3, clip_top, clip_bot, HitAction::WifiOpenHardware, CursorKind::Pointer);
    y += btn_h + sc(16.0, scale);

    // Power saving elevated card
    let ps_prof = d
        .connection
        .as_deref()
        .and_then(|cp| model::find_profile(&st.snap, cp))
        .filter(|p| p.kind == "wifi" && !p.hotspot)
        .cloned();
    let ps_why_h = draw::measure_wrapped_height(
        text,
        wifi::POWERSAVE_WHY,
        inner_w,
        12.0,
        scale,
        FontRole::UiRegular,
    );
    let ps_extra_h = if ps_prof.is_some() {
        sc(24.0, scale)
            + btn_h
            + sc(8.0, scale)
            + draw::measure_wrapped_height(
                text,
                wifi::POWERSAVE_WHEN,
                inner_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    } else {
        draw::measure_wrapped_height(
            text,
            "Connect to a network to set its power saving (or open Manage known networks).",
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        )
    };
    let ps_card_h = pad + sc(26.0, scale) + ps_why_h + sc(8.0, scale) + ps_extra_h + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, ps_card_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut py = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        "Power saving",
        scale,
        pal,
    );
    py = draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        py,
        inner_w,
        clip_top,
        clip_bot,
        wifi::POWERSAVE_WHY,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    py += sc(8.0, scale);
    if let Some(p) = ps_prof {
        py = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            &format!("For the network in use, \"{}\":", p.id),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        py += sc(6.0, scale);
        let items = wifi::powersave_items(p.powersave);
        let cur_lbl = items
            .iter()
            .find(|(v, _)| *v == p.powersave)
            .map(|(_, t)| t.as_str())
            .unwrap_or("Use the system default");
        let ps_r = Rect::new(x + pad, py, sc(340.0, scale).min(inner_w), btn_h);
        draw::draw_dropdown(
            surf,
            text,
            ps_r,
            cur_lbl,
            st.gate.is_none(),
            is_hovered_clipped(st, ps_r, clip_top, clip_bot),
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if st.gate.is_none() {
            push_hit_clipped(
                st,
                ps_r,
                clip_top,
                clip_bot,
                HitAction::WifiCyclePowersave,
                CursorKind::Pointer,
            );
        }
        py += ps_r.h + sc(6.0, scale);
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            wifi::POWERSAVE_WHEN,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            "Connect to a network to set its power saving (or open Manage known networks).",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    y += ps_card_h + sc(14.0, scale);

    // Country or region elevated card
    let reg_sum = st
        .wifi_reg
        .as_ref()
        .map(regdomain::summary)
        .unwrap_or_else(|| "Unknown".to_string());
    let cur_str = format!("Current: {reg_sum}");
    let why_str = format!("Why it matters: {}", regdomain::WORLD_WHY);
    let note = if !st.wifi_reg_helper {
        regdomain::CHANGE_NEEDS_HELPER.to_string()
    } else if let Some(ref g) = st.gate {
        g.clone()
    } else {
        regdomain::CHANGE_HOW.to_string()
    };
    let h1 = draw::measure_wrapped_height(text, &cur_str, inner_w, 12.0, scale, FontRole::UiBold);
    let h2 = draw::measure_wrapped_height(text, &why_str, inner_w, 12.0, scale, FontRole::UiRegular);
    let h3 = draw::measure_wrapped_height(text, &note, inner_w, 11.5, scale, FontRole::UiRegular);
    let reg_card_h = pad + sc(26.0, scale) + h1 + sc(6.0, scale) + h2 + sc(10.0, scale) + btn_h + sc(8.0, scale) + h3 + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, reg_card_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut ry = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        "Country or region for Wi-Fi",
        scale,
        pal,
    );
    ry = draw::draw_wrapped_text(
        surf, text, x + pad, ry, inner_w, clip_top, clip_bot, &cur_str, 12.0, scale,
        FontRole::UiBold, pal.text,
    );
    ry += sc(6.0, scale);
    ry = draw::draw_wrapped_text(
        surf, text, x + pad, ry, inner_w, clip_top, clip_bot, &why_str, 12.0, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    ry += sc(10.0, scale);
    let ch_r = Rect::new(x + pad, ry, pill_btn_width(text, "Change…", 98.0, scale), btn_h);
    let can_ch = st.wifi_reg_helper && st.gate.is_none();
    draw::draw_button(
        surf,
        text,
        ch_r,
        "Change…",
        can_ch,
        is_hovered_clipped(st, ch_r, clip_top, clip_bot),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if can_ch {
        push_hit_clipped(
            st,
            ch_r,
            clip_top,
            clip_bot,
            HitAction::WifiOpenRegDomain,
            CursorKind::Pointer,
        );
    }
    ry += ch_r.h + sc(8.0, scale);
    draw::draw_wrapped_text(
        surf, text, x + pad, ry, inner_w, clip_top, clip_bot, &note, 11.5, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    y + reg_card_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_airplane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Airplane mode",
        "Stop all wireless communication such as Wi-Fi and mobile broadband",
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let ro = st.gate.is_some() || !st.snap.running;
    let ap_on = st.snap.running && actions::airplane_on(&st.snap);

    // Master Airplane mode card
    let desc = "Turn this on to stop all wireless communication, such as Wi-Fi and mobile broadband.";
    let dh = draw::measure_wrapped_height(
        text,
        desc,
        inner_w - sc(106.0, scale),
        11.8,
        scale,
        FontRole::UiRegular,
    );
    let card1_h = (pad * 2 + sc(22.0, scale) + dh).max(sc(72.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, card1_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let h_lay = text.layout_line("Airplane mode", 13.5, scale, FontRole::UiBold);
    draw::draw_text_clipped(
        surf,
        text,
        x + pad,
        y + pad + h_lay.ascent_phys,
        x + w - sc(114.0, scale),
        clip_top,
        clip_bot,
        "Airplane mode",
        13.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        y + pad + h_lay.line_height_phys + sc(3.0, scale),
        inner_w - sc(106.0, scale),
        clip_top,
        clip_bot,
        desc,
        11.8,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let main_sw = draw::draw_switch(
        surf,
        text,
        x + w - pad - sc(82.0, scale),
        y + (card1_h - sc(26.0, scale)) / 2,
        ap_on,
        !ro,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if !ro {
        push_hit_clipped(
            st,
            main_sw,
            clip_top,
            clip_bot,
            HitAction::AirplaneToggleMain,
            CursorKind::Pointer,
        );
    }
    y += card1_h + sc(18.0, scale);

    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Wireless devices",
        scale,
        pal,
    );

    let has_wifi = st.snap.devices.iter().any(|d| d.kind == "wifi");
    let has_wwan = st.snap.devices.iter().any(|d| d.kind == "modem") || st.snap.wwan.hardware;
    let mut notes = Vec::new();
    if !has_wifi && !has_wwan {
        notes.push("This computer has no wireless adapter that NetworkManager switches; airplane mode changes nothing it uses.");
    }
    if has_wifi && !st.snap.wireless.hardware {
        notes.push("The Wi-Fi radio is off by a hardware switch or key.");
    }
    let notes_str = notes.join(" ");

    let row_h = sc(56.0, scale);
    let mut dev_card_h = 0;
    if has_wifi {
        dev_card_h += row_h;
    }
    if has_wwan {
        dev_card_h += row_h;
    }
    if !notes_str.is_empty() {
        dev_card_h += pad
            + draw::measure_wrapped_height(
                text,
                &notes_str,
                inner_w,
                12.0,
                scale,
                FontRole::UiRegular,
            )
            + pad;
    }
    dev_card_h = dev_card_h.max(sc(64.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, dev_card_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );

    let mut cy = y;
    if has_wifi {
        let lay = text.layout_line("Wi-Fi", 13.0, scale, FontRole::UiBold);
        draw::draw_text_clipped(
            surf,
            text,
            x + pad,
            cy + (row_h + lay.ascent_phys - lay.descent_phys) / 2,
            x + w - sc(110.0, scale),
            clip_top,
            clip_bot,
            "Wi-Fi",
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sw = draw::draw_switch(
            surf,
            text,
            x + w - pad - sc(82.0, scale),
            cy + (row_h - sc(26.0, scale)) / 2,
            st.snap.wireless.enabled,
            !ro,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                sw,
                clip_top,
                clip_bot,
                HitAction::AirplaneToggleWifi,
                CursorKind::Pointer,
            );
        }
        cy += row_h;
        if has_wwan || !notes_str.is_empty() {
            draw::fill_rect_clipped(
                surf,
                x + pad,
                cy - sc(1.0, scale).max(1),
                inner_w,
                sc(1.0, scale).max(1),
                clip_top,
                clip_bot,
                pal.border,
            );
        }
    }
    if has_wwan {
        let lay = text.layout_line("Mobile broadband", 13.0, scale, FontRole::UiBold);
        draw::draw_text_clipped(
            surf,
            text,
            x + pad,
            cy + (row_h + lay.ascent_phys - lay.descent_phys) / 2,
            x + w - sc(110.0, scale),
            clip_top,
            clip_bot,
            "Mobile broadband",
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sw = draw::draw_switch(
            surf,
            text,
            x + w - pad - sc(82.0, scale),
            cy + (row_h - sc(26.0, scale)) / 2,
            st.snap.wwan.enabled,
            !ro,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                sw,
                clip_top,
                clip_bot,
                HitAction::AirplaneToggleWwan,
                CursorKind::Pointer,
            );
        }
        cy += row_h;
        if !notes_str.is_empty() {
            draw::fill_rect_clipped(
                surf,
                x + pad,
                cy - sc(1.0, scale).max(1),
                inner_w,
                sc(1.0, scale).max(1),
                clip_top,
                clip_bot,
                pal.border,
            );
        }
    }
    if !notes_str.is_empty() {
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            cy + pad,
            inner_w,
            clip_top,
            clip_bot,
            &notes_str,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    y + dev_card_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_hotspot(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Mobile hotspot",
        "Share your Internet connection with other devices over Wi-Fi",
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let btn_h = sc(30.0, scale);

    let hs = st.hotspot_state.clone();
    let ro = st.gate.is_some();
    let can_sw = !ro && hs.capable && hs.why.is_empty();

    // Card 1: Hotspot master switch
    let why_h = if hs.why.is_empty() {
        0
    } else {
        sc(6.0, scale)
            + draw::measure_wrapped_height(
                text,
                &hs.why,
                inner_w - sc(106.0, scale),
                11.5,
                scale,
                FontRole::UiRegular,
            )
    };
    let c1_h = (pad * 2 + sc(22.0, scale) + why_h).max(sc(68.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c1_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let h_lay = text.layout_line(
        "Share my Internet connection with other devices",
        13.2,
        scale,
        FontRole::UiBold,
    );
    draw::draw_text_clipped(
        surf,
        text,
        x + pad,
        y + pad + h_lay.ascent_phys,
        x + w - sc(110.0, scale),
        clip_top,
        clip_bot,
        "Share my Internet connection with other devices",
        13.2,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    if !hs.why.is_empty() {
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + pad + h_lay.line_height_phys + sc(4.0, scale),
            inner_w - sc(106.0, scale),
            clip_top,
            clip_bot,
            &hs.why,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    let sw = draw::draw_switch(
        surf,
        text,
        x + w - pad - sc(82.0, scale),
        y + (c1_h - sc(26.0, scale)) / 2,
        hs.on,
        can_sw,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if can_sw {
        push_hit_clipped(st, sw, clip_top, clip_bot, HitAction::HotspotToggle, CursorKind::Pointer);
    }
    y += c1_h + sc(14.0, scale);

    // Card 2: Source & hotspot credentials
    let src_txt = if let Some(ref src) = hs.share_from {
        format!(
            "{} ({})",
            if src.connection_id.is_empty() {
                src.iface.as_str()
            } else {
                src.connection_id.as_str()
            },
            K::kind_word(&src.kind)
        )
    } else {
        "No Internet connection to share right now.".to_string()
    };
    let info_txt = if let Some(ref prof) = hs.profile {
        let band_lbl = wifi::BANDS
            .iter()
            .find(|(k, _)| *k == prof.band.as_str())
            .map(|(_, l)| *l)
            .unwrap_or("Any available");
        let pw = if st.hotspot_show_pw {
            if st.hotspot_pw_cached.is_empty() {
                "(saved in NetworkManager)"
            } else {
                st.hotspot_pw_cached.as_str()
            }
        } else {
            "••••••••••••"
        };
        format!(
            "Network name: {}\nNetwork password: {pw}\nNetwork band: {band_lbl}",
            prof.ssid.as_deref().unwrap_or(K::HOTSPOT_NAME)
        )
    } else {
        "No hotspot is set up yet: click Edit to set its name, password, and band.".to_string()
    };
    let s_h = draw::measure_wrapped_height(text, &src_txt, inner_w, 12.0, scale, FontRole::UiRegular);
    let i_h = draw::measure_wrapped_height(text, &info_txt, inner_w, 12.0, scale, FontRole::UiRegular);
    let edit_h = if st.hotspot_editing {
        sc(168.0, scale)
            + if st.hotspot_err.is_empty() {
                0
            } else {
                sc(22.0, scale)
            }
    } else {
        i_h + sc(12.0, scale) + btn_h
    };
    let c2_h = pad + sc(24.0, scale) + s_h + sc(14.0, scale) + edit_h + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c2_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut cy = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        "Share my Internet connection from",
        scale,
        pal,
    );
    cy = draw::draw_wrapped_text(
        surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &src_txt, 12.0, scale,
        FontRole::UiRegular, pal.text,
    );
    cy += sc(12.0, scale);
    draw::fill_rect_clipped(
        surf,
        x + pad,
        cy - sc(6.0, scale),
        inner_w,
        sc(1.0, scale).max(1),
        clip_top,
        clip_bot,
        pal.border,
    );
    if st.hotspot_editing {
        let lbl_w = sc(124.0, scale);
        let fx = x + pad + lbl_w;
        let fw = (inner_w - lbl_w).max(120);
        let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;

        draw::draw_text_clipped(
            surf, text, x + pad, cy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
            clip_top, clip_bot, "Network name:", 12.0, scale, FontRole::UiRegular, pal.text,
        );
        let sr = Rect::new(fx, cy, fw, btn_h);
        draw::draw_text_field(
            surf, text, sr, &st.hotspot_ssid_input, "Hotspot SSID",
            st.focused_field == Some(FieldId::HotspotSsid), !ro, false, false, scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, sr, clip_top, clip_bot, HitAction::FocusField(FieldId::HotspotSsid), CursorKind::Text);
        }
        cy += btn_h + sc(8.0, scale);

        let gen_w = pill_btn_width(text, "Generate", 86.0, scale);
        let pw_w = (fw - gen_w - sc(8.0, scale)).max(80);
        draw::draw_text_clipped(
            surf, text, x + pad, cy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
            clip_top, clip_bot, "Password:", 12.0, scale, FontRole::UiRegular, pal.text,
        );
        let pr = Rect::new(fx, cy, pw_w, btn_h);
        let pw_ph = if hs.profile.is_some() { "Leave blank to keep current" } else { "8 to 63 characters" };
        draw::draw_text_field(
            surf, text, pr, &st.hotspot_pw_input, pw_ph,
            st.focused_field == Some(FieldId::HotspotPw), !ro, false, false, scale, clip_top, clip_bot, pal,
        );
        let gr = Rect::new(fx + pw_w + sc(8.0, scale), cy, gen_w, btn_h);
        draw::draw_button(
            surf, text, gr, "Generate", !ro, is_hovered_clipped(st, gr, clip_top, clip_bot),
            false, scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, pr, clip_top, clip_bot, HitAction::FocusField(FieldId::HotspotPw), CursorKind::Text);
            push_hit_clipped(st, gr, clip_top, clip_bot, HitAction::HotspotGenPw, CursorKind::Pointer);
        }
        cy += btn_h + sc(8.0, scale);

        draw::draw_text_clipped(
            surf, text, x + pad, cy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
            clip_top, clip_bot, "Network band:", 12.0, scale, FontRole::UiRegular, pal.text,
        );
        let band_lbl = wifi::BANDS
            .get(st.hotspot_band_idx)
            .map(|(_, l)| *l)
            .unwrap_or("Any available");
        let br = Rect::new(fx, cy, fw.min(sc(220.0, scale)), btn_h);
        draw::draw_dropdown(
            surf, text, br, band_lbl, !ro, is_hovered_clipped(st, br, clip_top, clip_bot),
            scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, br, clip_top, clip_bot, HitAction::HotspotCycleBand, CursorKind::Pointer);
        }
        cy += btn_h + sc(12.0, scale);

        let save_r = Rect::new(x + pad, cy, pill_btn_width(text, "Save", 90.0, scale), btn_h);
        let canc_r = Rect::new(save_r.x + save_r.w + sc(8.0, scale), cy, pill_btn_width(text, "Cancel", 90.0, scale), btn_h);
        draw::draw_button(
            surf, text, save_r, "Save", !ro, is_hovered_clipped(st, save_r, clip_top, clip_bot),
            true, scale, clip_top, clip_bot, pal,
        );
        draw::draw_button(
            surf, text, canc_r, "Cancel", true, is_hovered_clipped(st, canc_r, clip_top, clip_bot),
            false, scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, save_r, clip_top, clip_bot, HitAction::HotspotSave, CursorKind::Pointer);
        }
        push_hit_clipped(st, canc_r, clip_top, clip_bot, HitAction::HotspotEditToggle, CursorKind::Pointer);
        if !st.hotspot_err.is_empty() {
            cy += btn_h + sc(6.0, scale);
            draw::draw_wrapped_text(
                surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &st.hotspot_err,
                11.5, scale, FontRole::UiRegular, pal.error_text,
            );
        }
    } else {
        cy = draw::draw_wrapped_text(
            surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &info_txt, 12.0, scale,
            FontRole::UiRegular, pal.text,
        );
        cy += sc(12.0, scale);
        let edit_r = Rect::new(x + pad, cy, pill_btn_width(text, "Edit", 88.0, scale), btn_h);
        draw::draw_button(
            surf, text, edit_r, "Edit", !ro, is_hovered_clipped(st, edit_r, clip_top, clip_bot),
            hs.profile.is_none(), scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, edit_r, clip_top, clip_bot, HitAction::HotspotEditToggle, CursorKind::Pointer);
        }
        if hs.profile.is_some() {
            let lbl = if st.hotspot_show_pw {
                "Hide password"
            } else {
                "Show password"
            };
            let btn_r = Rect::new(
                edit_r.x + edit_r.w + sc(8.0, scale),
                cy,
                pill_btn_width(text, lbl, 130.0, scale),
                btn_h,
            );
            draw::draw_button(
                surf,
                text,
                btn_r,
                lbl,
                true,
                is_hovered_clipped(st, btn_r, clip_top, clip_bot),
                false,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            push_hit_clipped(
                st,
                btn_r,
                clip_top,
                clip_bot,
                HitAction::HotspotToggleShowPw,
                CursorKind::Pointer,
            );
        }
    }
    y += c2_h + sc(14.0, scale);

    if hs.on {
        let head = format!(
            "Devices connected: {} of {}",
            hs.clients.len(),
            K::HOTSPOT_MAX
        );
        let rows_h = (hs.clients.len().max(1) as i32) * sc(22.0, scale);
        let c3_h = pad + sc(26.0, scale) + rows_h + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, c3_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut dy = draw_section_title(
            surf, text, x + pad, y + pad, inner_w, clip_top, clip_bot, &head, scale, pal,
        );
        if hs.clients.is_empty() {
            draw::draw_wrapped_text(
                surf,
                text,
                x + pad,
                dy,
                inner_w,
                clip_top,
                clip_bot,
                "No devices connected yet.",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        } else {
            for (mac, ip, name) in &hs.clients {
                let line = format!(
                    "{}   {}   {}",
                    if name.is_empty() { "(no name)" } else { name },
                    ip,
                    mac
                );
                dy = draw::draw_wrapped_text(
                    surf, text, x + pad, dy, inner_w, clip_top, clip_bot, &line, 12.0, scale,
                    FontRole::UiRegular, pal.text,
                );
            }
        }
        y += c3_h;
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn render_page_vpn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "VPN",
        "Manage WireGuard and OpenVPN tunnels, DNS leak protection, and kill switch",
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let btn_h = sc(30.0, scale);

    let add_w = pill_btn_width(text, "Add a VPN connection…", 184.0, scale);
    let add_r = Rect::new(x, y, add_w, btn_h);
    let can_add = st.gate.is_none() && st.snap.running;
    draw::draw_button(
        surf,
        text,
        add_r,
        "Add a VPN connection…",
        can_add,
        is_hovered_clipped(st, add_r, clip_top, clip_bot),
        true,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if can_add {
        push_hit_clipped(st, add_r, clip_top, clip_bot, HitAction::VpnAddHint, CursorKind::Pointer);
    }
    y += btn_h + sc(14.0, scale);

    let mut vpns: Vec<_> = st
        .snap
        .profiles
        .iter()
        .filter(|p| p.kind == "vpn" || p.kind == "wireguard")
        .cloned()
        .collect();
    vpns.sort_by(|a, b| a.id.to_lowercase().cmp(&b.id.to_lowercase()));

    if vpns.is_empty() {
        let empty_msg = "No VPN connection yet. Click \"Add a VPN connection…\" to import a WireGuard (.conf) or OpenVPN (.ovpn) file.";
        let eh = draw::measure_wrapped_height(
            text,
            empty_msg,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let empty_h = pad * 2 + eh;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, empty_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            empty_msg,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        y += empty_h + sc(14.0, scale);
    } else {
        let sel_uuid = st
            .vpn_selected_uuid
            .clone()
            .filter(|u| vpns.iter().any(|p| &p.uuid == u))
            .unwrap_or_else(|| vpns[0].uuid.clone());

        let row_h = sc(52.0, scale);
        let list_h = sc(12.0, scale) + (vpns.len() as i32) * row_h;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, list_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );

        let ic_sz = sc(22.0, scale) as u32;
        let row_inset = sc(6.0, scale);
        let mut ly = y + sc(6.0, scale);
        for p in &vpns {
            let r = Rect::new(x + row_inset, ly, w - 2 * row_inset, row_h);
            let rr = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
            let is_sel = p.uuid == sel_uuid;
            if is_sel {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.tile_sel,
                );
                draw::stroke_rounded_rect_clipped(
                    surf,
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    rr,
                    sc(1.0, scale).max(1),
                    clip_top,
                    clip_bot,
                    pal.tile_sel_line,
                );
            } else if is_hovered_clipped(st, r, clip_top, clip_bot) {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.hover_list,
                );
            }
            let ic_col = if is_sel || p.active_state == Some(K::AC_ACTIVATED) {
                ensure_visible_on_bg(pal.accent, if is_sel { pal.tile_sel } else { pal.card }, 3.5)
            } else {
                pal.text_dim
            };
            if let Some(pix) = icons_cache.get("network.adapter-vpn", ic_sz, ic_col) {
                draw::blit_icon_clipped(
                    surf,
                    r.x + sc(12.0, scale),
                    r.y + (row_h - pix.h as i32) / 2,
                    clip_top,
                    clip_bot,
                    pix,
                );
            }
            let kind_w = match p.vpn_kind.as_deref() {
                Some("wireguard") => "WireGuard",
                Some("openvpn") => "OpenVPN",
                Some(other) => other,
                None => "VPN",
            };
            let srv = if p.server.is_empty() {
                String::new()
            } else {
                format!(" · {}", p.server)
            };
            let sub = format!("{kind_w}{srv}");

            let status_pill = match p.active_state {
                Some(K::AC_ACTIVATED) => Some(("Connected", true)),
                Some(K::AC_ACTIVATING) => Some(("Connecting…", false)),
                Some(K::AC_DEACTIVATING) => Some(("Disconnecting…", false)),
                _ => None,
            };
            let mut max_tx = r.x + r.w - sc(12.0, scale);
            if let Some((slbl, is_on)) = status_pill {
                let sw = draw::measure_status_pill_w(text, slbl, true, scale);
                let sh = sc(22.0, scale);
                let sr = Rect::new(r.x + r.w - sc(12.0, scale) - sw, r.y + (row_h - sh) / 2, sw, sh);
                if is_on {
                    draw::draw_status_pill(
                        surf,
                        text,
                        sr,
                        slbl,
                        pal.green_bg,
                        pal.green_line,
                        ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
                        Some(pal.green),
                        scale,
                        clip_top,
                        clip_bot,
                    );
                } else {
                    draw::draw_status_pill(
                        surf,
                        text,
                        sr,
                        slbl,
                        pal.yellow_bg,
                        pal.yellow_line,
                        ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                        Some(pal.yellow),
                        scale,
                        clip_top,
                        clip_bot,
                    );
                }
                max_tx = sr.x - sc(10.0, scale);
            }

            let n_lay = text.layout_line(&p.id, 12.6, scale, FontRole::UiBold);
            let s_lay = text.layout_line(&sub, 11.4, scale, FontRole::UiRegular);
            let ty = r.y + (row_h - (n_lay.line_height_phys + sc(2.0, scale) + s_lay.line_height_phys)) / 2;
            draw::draw_text_clipped(
                surf,
                text,
                r.x + sc(44.0, scale),
                ty + n_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &p.id,
                12.6,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw::draw_text_clipped(
                surf,
                text,
                r.x + sc(44.0, scale),
                ty + n_lay.line_height_phys + sc(2.0, scale) + s_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &sub,
                11.4,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            push_hit_clipped(
                st,
                r,
                clip_top,
                clip_bot,
                HitAction::VpnSelect(p.uuid.clone()),
                CursorKind::Pointer,
            );
            ly += row_h;
        }
        y += list_h + sc(12.0, scale);

        if let Some(sel) = vpns.iter().find(|p| p.uuid == sel_uuid) {
            let ro = st.gate.is_some();
            let on = sel.active.is_some();
            let c_lbl = if on { "Disconnect" } else { "Connect" };
            let b1 = Rect::new(x, y, pill_btn_width(text, c_lbl, 106.0, scale), btn_h);
            let b2 = Rect::new(
                b1.x + b1.w + sc(8.0, scale),
                y,
                pill_btn_width(text, "Advanced options", 140.0, scale),
                btn_h,
            );
            let b3 = Rect::new(
                b2.x + b2.w + sc(8.0, scale),
                y,
                pill_btn_width(text, "Remove", 92.0, scale),
                btn_h,
            );
            draw::draw_button(
                surf, text, b1, c_lbl, !ro, is_hovered_clipped(st, b1, clip_top, clip_bot),
                !on, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, b2, "Advanced options", true,
                is_hovered_clipped(st, b2, clip_top, clip_bot), false, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, b3, "Remove", !ro, is_hovered_clipped(st, b3, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    b1,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleConnect(sel.path.clone()),
                    CursorKind::Pointer,
                );
                push_hit_clipped(
                    st,
                    b3,
                    clip_top,
                    clip_bot,
                    HitAction::VpnRemove(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            push_hit_clipped(
                st,
                b2,
                clip_top,
                clip_bot,
                HitAction::VpnOpenProps(sel.path.clone()),
                CursorKind::Pointer,
            );
            y += btn_h + sc(14.0, scale);

            // Selected VPN details elevated card
            let card_h = sc(162.0, scale);
            draw::draw_card_clipped(
                surf,
                Rect::new(x, y, w, card_h),
                clip_top,
                clip_bot,
                scale,
                &pal.tok,
            );
            let mut cy = y + pad;
            let cx = x + pad;
            cy = draw_section_title(surf, text, cx, cy, inner_w, clip_top, clip_bot, &sel.id, scale, pal);
            let rx = sel.stats.rx_bytes.unwrap_or(0);
            let tx = sel.stats.tx_bytes.unwrap_or(0);
            let tr = if sel.active_state == Some(K::AC_ACTIVATED) {
                format!(
                    "Live traffic: Received {} · Sent {}",
                    model::format_bytes(rx),
                    model::format_bytes(tx)
                )
            } else {
                "Traffic: not connected".to_string()
            };
            cy = draw::draw_wrapped_text(
                surf, text, cx, cy, inner_w, clip_top, clip_bot, &tr, 11.5, scale,
                FontRole::UiRegular, pal.text_dim,
            );
            cy += sc(8.0, scale);
            let c1 = draw::draw_checkbox(
                surf,
                text,
                cx,
                cy,
                "Block DNS leaks (route all DNS queries through this VPN)",
                sel.dns_leak,
                !ro,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    c1,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleDnsLeak(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            cy += c1.h + sc(4.0, scale);
            let c2 = draw::draw_checkbox(
                surf,
                text,
                cx,
                cy,
                "Allow local network (LAN, shared folders, printers)",
                sel.allow_lan,
                !ro,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    c2,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleAllowLan(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            cy += c2.h + sc(4.0, scale);
            let c3 = draw::draw_checkbox(
                surf,
                text,
                cx,
                cy,
                "Connect automatically",
                sel.autoconnect,
                !ro,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    c3,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleAutoConnect(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            y += card_h + sc(12.0, scale);
        }
    }

    if !st.vpn_status_msg.is_empty() {
        y = draw::draw_wrapped_text(
            surf, text, x, y, w, clip_top, clip_bot, &st.vpn_status_msg, 12.0, scale,
            FontRole::UiRegular, pal.text_dim,
        );
        y += sc(10.0, scale);
    }

    // VPN Kill Switch elevated card
    let ks_txt = if st.kill_switch.active {
        let lan = if st.kill_switch.allow_lan {
            "local network allowed"
        } else {
            "local network blocked"
        };
        format!(
            "Active ({}; {lan}): all other outgoing traffic is blocked.",
            if st.kill_switch.vpn_name.is_empty() {
                "VPN"
            } else {
                &st.kill_switch.vpn_name
            }
        )
    } else if !st.kill_switch.available {
        "Requires the NFUA Firewall system helper, which is not installed.".to_string()
    } else {
        "Off: blocks all outgoing traffic outside the VPN tunnel if it disconnects.".to_string()
    };
    let ks_th =
        draw::measure_wrapped_height(text, &ks_txt, inner_w, 11.8, scale, FontRole::UiRegular);
    let ks_h = pad + sc(26.0, scale) + ks_th + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, ks_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let ks_x = x + pad;
    let ks_y = draw_section_title(
        surf,
        text,
        ks_x,
        y + pad,
        inner_w - sc(90.0, scale),
        clip_top,
        clip_bot,
        "VPN Kill Switch",
        scale,
        pal,
    );
    let ks_can_toggle = st.kill_switch.available && st.gate.is_none();
    let ks_sw = draw::draw_switch(
        surf,
        text,
        x + w - pad - sc(82.0, scale),
        y + pad - sc(2.0, scale),
        st.kill_switch.active,
        ks_can_toggle,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if ks_can_toggle {
        push_hit_clipped(
            st,
            ks_sw,
            clip_top,
            clip_bot,
            HitAction::VpnToggleKillSwitch,
            CursorKind::Pointer,
        );
    }
    draw::draw_wrapped_text(
        surf, text, ks_x, ks_y, inner_w - sc(96.0, scale), clip_top, clip_bot, &ks_txt, 11.8, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    y + ks_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_proxy(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        "Proxy",
        "Configure automatic PAC scripts or a manual HTTP/HTTPS proxy server",
        scale,
        pal,
    );
    let ro = st.gate.is_some();
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let field_h = sc(30.0, scale);
    let btn_h = sc(30.0, scale);

    // Card 1: Automatic proxy setup
    let auto_desc = "A setup script (PAC file) from the network tells programs which proxy to use.";
    let ad_h =
        draw::measure_wrapped_height(text, auto_desc, inner_w, 11.8, scale, FontRole::UiRegular);
    let err1_h = if st.proxy_ui.script_err.is_empty() {
        0
    } else {
        sc(4.0, scale)
            + draw::measure_wrapped_height(
                text,
                &st.proxy_ui.script_err,
                inner_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    };
    let c1_h = pad + sc(26.0, scale) + ad_h + sc(10.0, scale) + sc(26.0, scale) + sc(12.0, scale) + sc(20.0, scale) + field_h + err1_h + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c1_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut cy = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        "Automatic proxy setup",
        scale,
        pal,
    );
    cy = draw::draw_wrapped_text(
        surf, text, x + pad, cy, inner_w, clip_top, clip_bot, auto_desc, 11.8, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    cy += sc(10.0, scale);
    let auto_sw = draw::draw_switch(
        surf, text, x + pad, cy, st.proxy_ui.auto_on, !ro, scale, clip_top, clip_bot, pal,
    );
    if !ro {
        push_hit_clipped(
            st,
            auto_sw,
            clip_top,
            clip_bot,
            HitAction::ProxyToggleAuto,
            CursorKind::Pointer,
        );
    }
    cy += auto_sw.h + sc(12.0, scale);
    cy = draw::draw_wrapped_text(
        surf, text, x + pad, cy, inner_w, clip_top, clip_bot, "Script address", 12.0, scale,
        FontRole::UiBold, pal.text,
    );
    cy += sc(4.0, scale);
    let sf_r = Rect::new(x + pad, cy, inner_w, field_h);
    let sf_en = !ro && st.proxy_ui.auto_on;
    draw::draw_text_field(
        surf,
        text,
        sf_r,
        &st.proxy_ui.script,
        "http://proxy.example/proxy.pac",
        st.focused_field == Some(FieldId::ProxyScript),
        sf_en,
        !st.proxy_ui.script_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if sf_en {
        push_hit_clipped(
            st,
            sf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyScript),
            CursorKind::Text,
        );
    }
    cy += sf_r.h + sc(4.0, scale);
    if !st.proxy_ui.script_err.is_empty() {
        draw::draw_wrapped_text(
            surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &st.proxy_ui.script_err, 11.5,
            scale, FontRole::UiRegular, pal.error_text,
        );
    }
    y += c1_h + sc(14.0, scale);

    // Card 2: Manual proxy setup
    let man_desc = "Send web and file transfers through a proxy server.";
    let md_h =
        draw::measure_wrapped_height(text, man_desc, inner_w, 11.8, scale, FontRole::UiRegular);
    let bypass_lbl = "Go straight, without the proxy, to these addresses (separate them with semicolons):";
    let bl_h =
        draw::measure_wrapped_height(text, bypass_lbl, inner_w, 12.0, scale, FontRole::UiRegular);
    let err2_h = if st.proxy_ui.host_err.is_empty() {
        0
    } else {
        sc(4.0, scale)
            + draw::measure_wrapped_height(
                text,
                &st.proxy_ui.host_err,
                inner_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    };
    let foot_note = "Web browsers and command-line programs read the proxy when you sign in: sign out and in again after a change. A setup script reaches only programs that ask the desktop.";
    let fn_h =
        draw::measure_wrapped_height(text, foot_note, inner_w, 11.4, scale, FontRole::UiRegular);
    let st_h = if st.proxy_ui.status_msg.is_empty() {
        0
    } else {
        sc(6.0, scale)
            + draw::measure_wrapped_height(
                text,
                &st.proxy_ui.status_msg,
                inner_w,
                11.8,
                scale,
                FontRole::UiRegular,
            )
    };

    let c2_h = pad
        + sc(26.0, scale)
        + md_h
        + sc(10.0, scale)
        + sc(26.0, scale)
        + sc(12.0, scale)
        + sc(20.0, scale)
        + field_h
        + err2_h
        + sc(12.0, scale)
        + bl_h
        + sc(5.0, scale)
        + sc(48.0, scale)
        + sc(10.0, scale)
        + sc(24.0, scale)
        + sc(14.0, scale)
        + btn_h
        + sc(12.0, scale)
        + fn_h
        + st_h
        + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c2_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );

    let mut my = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        "Manual proxy setup",
        scale,
        pal,
    );
    my = draw::draw_wrapped_text(
        surf, text, x + pad, my, inner_w, clip_top, clip_bot, man_desc, 11.8, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    my += sc(10.0, scale);
    let man_sw = draw::draw_switch(
        surf, text, x + pad, my, st.proxy_ui.manual_on, !ro, scale, clip_top, clip_bot, pal,
    );
    if !ro {
        push_hit_clipped(
            st,
            man_sw,
            clip_top,
            clip_bot,
            HitAction::ProxyToggleManual,
            CursorKind::Pointer,
        );
    }
    my += man_sw.h + sc(12.0, scale);

    let port_w = sc(96.0, scale);
    let gap = sc(10.0, scale);
    let host_w = (inner_w - port_w - gap).max(sc(120.0, scale));
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiBold).ascent_phys;
    draw::draw_text_clipped(
        surf, text, x + pad, my + asc, x + pad + host_w, clip_top, clip_bot, "Address", 12.0,
        scale, FontRole::UiBold, pal.text,
    );
    draw::draw_text_clipped(
        surf, text, x + pad + host_w + gap, my + asc, x + pad + inner_w, clip_top, clip_bot, "Port",
        12.0, scale, FontRole::UiBold, pal.text,
    );
    my += sc(20.0, scale);

    let man_en = !ro && st.proxy_ui.manual_on;
    let hf_r = Rect::new(x + pad, my, host_w, field_h);
    let pf_r = Rect::new(x + pad + host_w + gap, my, port_w, field_h);
    draw::draw_text_field(
        surf,
        text,
        hf_r,
        &st.proxy_ui.host,
        "proxy.example",
        st.focused_field == Some(FieldId::ProxyHost),
        man_en,
        !st.proxy_ui.host_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    draw::draw_text_field(
        surf,
        text,
        pf_r,
        &st.proxy_ui.port,
        "3128",
        st.focused_field == Some(FieldId::ProxyPort),
        man_en,
        !st.proxy_ui.host_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if man_en {
        push_hit_clipped(
            st,
            hf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyHost),
            CursorKind::Text,
        );
        push_hit_clipped(
            st,
            pf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyPort),
            CursorKind::Text,
        );
    }
    my += hf_r.h + sc(4.0, scale);
    if !st.proxy_ui.host_err.is_empty() {
        my = draw::draw_wrapped_text(
            surf, text, x + pad, my, inner_w, clip_top, clip_bot, &st.proxy_ui.host_err, 11.5,
            scale, FontRole::UiRegular, pal.error_text,
        );
    }
    my += sc(8.0, scale);

    my = draw::draw_wrapped_text(
        surf, text, x + pad, my, inner_w, clip_top, clip_bot, bypass_lbl, 12.0, scale,
        FontRole::UiRegular, pal.text,
    );
    my += sc(5.0, scale);
    let bf_r = Rect::new(x + pad, my, inner_w, sc(48.0, scale));
    draw::draw_text_field(
        surf,
        text,
        bf_r,
        &st.proxy_ui.bypass,
        "*.intra.example; 192.0.2.0/24",
        st.focused_field == Some(FieldId::ProxyBypass),
        man_en,
        !st.proxy_ui.bypass_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if man_en {
        push_hit_clipped(
            st,
            bf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyBypass),
            CursorKind::Text,
        );
    }
    my += bf_r.h + sc(10.0, scale);

    let local_r = draw::draw_checkbox(
        surf,
        text,
        x + pad,
        my,
        "Don't use the proxy server for local (intranet) addresses",
        st.proxy_ui.bypass_local,
        man_en,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if man_en {
        push_hit_clipped(
            st,
            local_r,
            clip_top,
            clip_bot,
            HitAction::ProxyToggleLocal,
            CursorKind::Pointer,
        );
    }
    my += local_r.h + sc(14.0, scale);

    let save_r = Rect::new(x + pad, my, pill_btn_width(text, "Save", 92.0, scale), btn_h);
    draw::draw_button(
        surf,
        text,
        save_r,
        "Save",
        !ro,
        is_hovered_clipped(st, save_r, clip_top, clip_bot),
        true,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if !ro {
        push_hit_clipped(st, save_r, clip_top, clip_bot, HitAction::ProxySave, CursorKind::Pointer);
    }
    if st.proxy_ui.has_backup && !ro {
        let u_w = pill_btn_width(text, "Restore previous", 138.0, scale);
        let u_r = Rect::new(save_r.x + save_r.w + sc(10.0, scale), my, u_w, btn_h);
        draw::draw_button(
            surf,
            text,
            u_r,
            "Restore previous",
            true,
            is_hovered_clipped(st, u_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(st, u_r, clip_top, clip_bot, HitAction::ProxyUndo, CursorKind::Pointer);
    }
    my += save_r.h + sc(12.0, scale);

    my = draw::draw_wrapped_text(
        surf, text, x + pad, my, inner_w, clip_top, clip_bot, foot_note, 11.4, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    if !st.proxy_ui.status_msg.is_empty() {
        my += sc(6.0, scale);
        draw::draw_wrapped_text(
            surf, text, x + pad, my, inner_w, clip_top, clip_bot, &st.proxy_ui.status_msg, 11.8,
            scale, FontRole::UiRegular, pal.text_dim,
        );
    }
    y + c2_h
}

fn render_adapters(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.page);

    let line_t = sc(1.0, scale).max(1);
    // Menubar on sidebar surface
    let mb_h = sc(28.0, scale);
    surf.fill_rect(0, 0, w, mb_h, pal.nav);
    surf.fill_rect(0, mb_h - line_t, w, line_t, pal.border);

    let mut mx = sc(8.0, scale);
    let mut add_menu = |label: &str, act: HitAction| {
        let lay = text.layout_line(label, 12.0, scale, FontRole::UiRegular);
        let mw = lay.width_phys + sc(18.0, scale);
        let r = Rect::new(mx, sc(3.0, scale), mw, mb_h - sc(6.0, scale));
        if is_hovered(st, r) {
            let rr = ModernTokens::radius_px(6, r.w, r.h, scale);
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rr, 0, mb_h, pal.tok.hover);
        }
        surf.draw_text(
            text,
            r.x + sc(9.0, scale),
            r.y + (r.h + lay.ascent_phys - lay.descent_phys) / 2,
            r.x + r.w,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        st.menubar_rects.push((r.x, 0, r.w, mb_h));
        push_hit(st, r, act, CursorKind::Pointer);
        mx += mw + sc(2.0, scale);
    };
    add_menu("View", HitAction::MenuView);
    add_menu("Help", HitAction::MenuHelp);
    if !st.view_stack.is_empty() {
        let lay = text.layout_line("‹ Back to Network Settings", 11.8, scale, FontRole::UiBold);
        let bw = lay.width_phys + sc(18.0, scale);
        let br = Rect::new(w - bw - sc(8.0, scale), sc(3.0, scale), bw, mb_h - sc(6.0, scale));
        if is_hovered(st, br) {
            let rr = ModernTokens::radius_px(999, br.w, br.h, scale);
            draw::fill_rounded_rect_clipped(
                surf, br.x, br.y, br.w, br.h, rr, 0, mb_h, pal.tok.accent_soft,
            );
        }
        surf.draw_text(
            text,
            br.x + sc(9.0, scale),
            br.y + (br.h + lay.ascent_phys - lay.descent_phys) / 2,
            w,
            "‹ Back to Network Settings",
            11.8,
            scale,
            FontRole::UiBold,
            pal.link,
        );
        push_hit(st, br, HitAction::ReturnView, CursorKind::Pointer);
    }

    // Toolbar
    let tb_y = mb_h;
    let tb_h = sc(40.0, scale);
    surf.fill_rect(0, tb_y, w, tb_h, pal.nav);
    surf.fill_rect(0, tb_y + tb_h - line_t, w, line_t, pal.border);

    let sel_dev = st
        .adapter_selected_iface
        .as_deref()
        .and_then(|i| model::find_device(&st.snap, i))
        .cloned();
    let ro = st.gate.is_some();
    let has_sel = sel_dev.is_some();
    let has_prof = sel_dev
        .as_ref()
        .and_then(|d| model::profile_for_device(&st.snap, d))
        .is_some();
    let dis_label = if sel_dev.as_ref().map(|d| d.disabled).unwrap_or(false) {
        "Enable device"
    } else {
        "Disable device"
    };

    let tools: &[(&str, &str, bool, HitAction)] = &[
        (
            "network.tool-disable",
            dis_label,
            has_sel && !ro && sel_dev.as_ref().map(|d| d.managed).unwrap_or(false),
            HitAction::AdapterToolDisable,
        ),
        (
            "network.tool-diagnose",
            "Diagnose",
            has_sel,
            HitAction::AdapterToolDiagnose,
        ),
        (
            "network.tool-rename",
            "Rename",
            has_sel && !ro && has_prof,
            HitAction::AdapterToolRename,
        ),
        (
            "network.tool-status",
            "View status",
            has_sel,
            HitAction::AdapterToolStatus,
        ),
        (
            "network.tool-properties",
            "Properties",
            has_sel && has_prof,
            HitAction::AdapterToolProps,
        ),
    ];

    let mut tx = sc(10.0, scale);
    let tic = sc(15.0, scale) as u32;
    for (slot, label, enabled, act) in tools {
        let lay = text.layout_line(label, 11.8, scale, FontRole::UiRegular);
        let tw = sc(28.0, scale) + lay.width_phys + sc(12.0, scale);
        if tx + tw > w - sc(6.0, scale) {
            break;
        }
        let r = Rect::new(tx, tb_y + sc(5.0, scale), tw, tb_h - sc(10.0, scale));
        let rr = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
        let hov = *enabled && is_hovered(st, r);
        if hov {
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rr, tb_y, tb_y + tb_h, pal.tok.hover);
            draw::stroke_rounded_rect_clipped(
                surf, r.x, r.y, r.w, r.h, rr, line_t, tb_y, tb_y + tb_h, pal.border_strong,
            );
        }
        let col = if *enabled { pal.text } else { pal.text_disabled };
        let ic_col = if *enabled {
            ensure_visible_on_bg(pal.accent, pal.nav, 3.5)
        } else {
            pal.text_disabled
        };
        if let Some(pix) = icons_cache.get(slot, tic, ic_col) {
            surf.blit_icon(r.x + sc(8.0, scale), r.y + (r.h - pix.h as i32) / 2, pix);
        }
        surf.draw_text(
            text,
            r.x + sc(28.0, scale),
            r.y + (r.h + lay.ascent_phys - lay.descent_phys) / 2,
            r.x + r.w - sc(6.0, scale),
            label,
            11.8,
            scale,
            FontRole::UiRegular,
            col,
        );
        if *enabled {
            push_hit(st, r, act.clone(), CursorKind::Pointer);
        }
        tx += tw + sc(6.0, scale);
    }

    let mut body_y = tb_y + tb_h;
    let bmsg = banner_message(st);
    body_y += draw_banner(surf, text, 0, body_y, w, &bmsg, pal, scale);

    let devs: Vec<_> = model::visible_devices(&st.snap, st.show_hidden_adapters)
        .into_iter()
        .cloned()
        .collect();
    let sb_w = sc(12.0, scale);
    let clip_top = body_y;
    let clip_bot = h;
    st.viewport_h = (h - body_y).max(1);

    if st.adapters_view == "details" {
        let pad = sc(14.0, scale);
        let card_x = pad;
        let card_y = body_y + pad;
        let card_w = (w - 2 * pad - sb_w).max(200);
        let card_h = (h - card_y - pad).max(80);
        draw::draw_card_clipped(
            surf,
            Rect::new(card_x, card_y, card_w, card_h),
            body_y,
            h,
            scale,
            &pal.tok,
        );

        let hdr_h = sc(30.0, scale);
        let hdr_r = ModernTokens::radius_px(pal.tok.r_card, card_w, hdr_h * 2, scale);
        draw::fill_rounded_rect_clipped(
            surf,
            card_x + line_t,
            card_y + line_t,
            card_w - 2 * line_t,
            hdr_h,
            hdr_r,
            card_y,
            card_y + hdr_h,
            pal.card2,
        );
        surf.fill_rect(card_x + line_t, card_y + hdr_h, card_w - 2 * line_t, line_t, pal.border);

        let cw = details_column_widths(card_w - sc(24.0, scale), scale);
        let cols = [
            ("Name", cw[0]),
            ("Status", cw[1]),
            ("Device name", cw[2]),
            ("Connectivity", cw[3]),
            ("Kind", cw[4]),
        ];
        let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiBold).ascent_phys;
        let mut cx = card_x + sc(12.0, scale);
        for &(cname, cw) in &cols {
            surf.draw_text(
                text,
                cx,
                card_y + (hdr_h + asc) / 2 - sc(1.0, scale),
                (cx + cw - sc(6.0, scale)).min(card_x + card_w),
                cname,
                11.8,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            cx += cw;
        }
        let rows_top = card_y + hdr_h + line_t;
        let rows_bot = card_y + card_h - line_t;
        st.viewport_h = (rows_bot - rows_top).max(1);
        let row_h = sc(32.0, scale);
        let row_ic = sc(16.0, scale) as u32;
        let mut ry = rows_top + sc(4.0, scale) - st.scroll_y;
        let r_asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
        for d in &devs {
            let r = Rect::new(card_x + sc(6.0, scale), ry, card_w - sc(12.0, scale), row_h);
            let rr = ModernTokens::radius_px(8, r.w, r.h, scale);
            let is_sel = st.adapter_selected_iface.as_deref() == Some(d.iface.as_str());
            if is_sel {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, rows_top, rows_bot, pal.tile_sel,
                );
            } else if is_hovered_clipped(st, r, rows_top, rows_bot) {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, rows_top, rows_bot, pal.hover_list,
                );
            }
            if let Some(pix) = icons_cache.get(icons::adapter_slot(d, None), row_ic, pal.text) {
                draw::blit_icon_clipped(
                    surf,
                    r.x + sc(8.0, scale),
                    ry + (row_h - pix.h as i32) / 2,
                    rows_top,
                    rows_bot,
                    pix,
                );
            }
            let vals = [
                model::tile_name(&st.snap, d),
                model::adapter_status_line(d),
                if d.description.is_empty() {
                    d.iface.clone()
                } else {
                    d.description.clone()
                },
                if d.state == K::ACTIVATED {
                    model::ip_connectivity_text(d, 4).to_string()
                } else {
                    String::new()
                },
                K::kind_word(&d.kind),
            ];
            let mut rx = card_x + sc(12.0, scale);
            for (i, (_, cw)) in cols.iter().enumerate() {
                let x_off = if i == 0 { sc(24.0, scale) } else { 0 };
                let elided = text.elide_right(
                    &vals[i],
                    *cw - x_off - sc(8.0, scale),
                    11.8,
                    scale,
                    FontRole::UiRegular,
                );
                draw::draw_text_clipped(
                    surf,
                    text,
                    rx + x_off,
                    ry + (row_h + r_asc) / 2 - sc(2.0, scale),
                    (rx + *cw - sc(6.0, scale)).min(card_x + card_w - sc(8.0, scale)),
                    rows_top,
                    rows_bot,
                    &elided,
                    11.8,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                rx += *cw;
            }
            push_hit_clipped(
                st,
                r,
                rows_top,
                rows_bot,
                HitAction::AdapterSelect(d.iface.clone()),
                CursorKind::Pointer,
            );
            ry += row_h;
        }
        st.content_h = (devs.len() as i32) * row_h + sc(8.0, scale);
        let sb_rect = Rect::new(w - sb_w, rows_top, sb_w, st.viewport_h);
        if let Some(thumb) = draw::draw_scrollbar(
            surf,
            sb_rect.x,
            sb_rect.y,
            sb_rect.w,
            sb_rect.h,
            st.content_h,
            st.scroll_y,
            st.scroll_dragging || is_hovered(st, sb_rect),
            scale,
            pal,
        ) {
            st.scroll_track = sb_rect;
            st.scroll_thumb = Some(thumb);
        }
    } else {
        // Elevated 12 lpx adapter cards grid
        let tile_w = sc(274.0, scale);
        let tile_h = sc(72.0, scale);
        let gap_x = sc(12.0, scale);
        let gap_y = sc(12.0, scale);
        let pad = sc(16.0, scale);
        let usable_w = (w - sb_w - pad).max(tile_w);
        let cols_n = (usable_w / (tile_w + gap_x)).max(1);
        let ic_sz = sc(32.0, scale) as u32;
        let asc = text.layout_line("Ag", 12.2, scale, FontRole::UiBold).ascent_phys;
        let lh = sc(16.5, scale);

        for (idx, d) in devs.iter().enumerate() {
            let col = (idx as i32) % cols_n;
            let row = (idx as i32) / cols_n;
            let tx = pad + col * (tile_w + gap_x);
            let ty = body_y + pad + row * (tile_h + gap_y) - st.scroll_y;
            let r = Rect::new(tx, ty, tile_w, tile_h);
            let is_sel = st.adapter_selected_iface.as_deref() == Some(d.iface.as_str());
            let hov = is_hovered_clipped(st, r, clip_top, clip_bot);
            if is_sel {
                draw::draw_card_tinted_clipped(
                    surf,
                    r,
                    pal.tile_sel,
                    pal.tile_sel_line,
                    clip_top,
                    clip_bot,
                    scale,
                    &pal.tok,
                );
            } else if hov {
                draw::draw_card_tinted_clipped(
                    surf,
                    r,
                    pal.tok.hover,
                    pal.border_strong,
                    clip_top,
                    clip_bot,
                    scale,
                    &pal.tok,
                );
            } else {
                draw::draw_card_clipped(surf, r, clip_top, clip_bot, scale, &pal.tok);
            }

            let well_sz = sc(44.0, scale);
            let well_x = r.x + sc(12.0, scale);
            let well_y = r.y + (tile_h - well_sz) / 2;
            let well_r = ModernTokens::radius_px(10, well_sz, well_sz, scale);
            let well_bg = if d.state == K::ACTIVATED {
                pal.green_bg
            } else {
                pal.card2
            };
            draw::fill_rounded_rect_clipped(
                surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
            );
            let ic_col = if d.state == K::ACTIVATED {
                ensure_visible_on_bg(pal.green, well_bg, 3.5)
            } else {
                pal.text_dim
            };
            if let Some(pix) = icons_cache.get(icons::adapter_slot(d, None), ic_sz, ic_col) {
                draw::blit_icon_clipped(
                    surf,
                    well_x + (well_sz - pix.w as i32) / 2,
                    well_y + (well_sz - pix.h as i32) / 2,
                    clip_top,
                    clip_bot,
                    pix,
                );
            }
            let text_x = well_x + well_sz + sc(12.0, scale);
            let max_tw = (r.x + r.w - text_x - sc(10.0, scale)).max(40);
            let line1 = model::tile_name(&st.snap, d);
            let line2 = model::adapter_status_line(d);
            let line3 = if d.description.is_empty() {
                d.iface.clone()
            } else {
                d.description.clone()
            };
            let y0 = r.y + sc(10.0, scale);
            if st.adapter_renaming_iface.as_deref() == Some(d.iface.as_str()) {
                let edit_r = Rect::new(text_x, y0 - sc(2.0, scale), max_tw, sc(24.0, scale));
                draw::draw_text_field(
                    surf, text, edit_r, &st.adapter_rename_buf, "", true, true, false, false,
                    scale, clip_top, clip_bot, pal,
                );
            } else {
                let e1 = text.elide_right(&line1, max_tw, 12.2, scale, FontRole::UiBold);
                draw::draw_text_clipped(
                    surf, text, text_x, y0 + asc, text_x + max_tw, clip_top, clip_bot, &e1, 12.2,
                    scale, FontRole::UiBold, pal.text,
                );
            }
            let e2 = text.elide_right(&line2, max_tw, 11.4, scale, FontRole::UiRegular);
            let e3 = text.elide_right(&line3, max_tw, 11.2, scale, FontRole::UiRegular);
            draw::draw_text_clipped(
                surf,
                text,
                text_x,
                y0 + lh + asc,
                text_x + max_tw,
                clip_top,
                clip_bot,
                &e2,
                11.4,
                scale,
                FontRole::UiRegular,
                if d.state == K::ACTIVATED {
                    ensure_visible_on_bg(pal.green, pal.card, 4.5)
                } else {
                    pal.text_dim
                },
            );
            draw::draw_text_clipped(
                surf, text, text_x, y0 + lh * 2 + asc, text_x + max_tw, clip_top, clip_bot, &e3,
                11.2, scale, FontRole::UiRegular, pal.text_dim,
            );
            push_hit_clipped(
                st,
                r,
                clip_top,
                clip_bot,
                HitAction::AdapterSelect(d.iface.clone()),
                CursorKind::Pointer,
            );
        }
        let rows_n = ((devs.len() as i32) + cols_n - 1) / cols_n;
        st.content_h = pad * 2 + rows_n * (tile_h + gap_y);
        let sb_rect = Rect::new(w - sb_w, body_y, sb_w, st.viewport_h);
        if let Some(thumb) = draw::draw_scrollbar(
            surf,
            sb_rect.x,
            sb_rect.y,
            sb_rect.w,
            sb_rect.h,
            st.content_h,
            st.scroll_y,
            st.scroll_dragging || is_hovered(st, sb_rect),
            scale,
            pal,
        ) {
            st.scroll_track = sb_rect;
            st.scroll_thumb = Some(thumb);
        }
    }
}

fn render_status_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = w - 2 * pad;
    let btn_h = sc(30.0, scale);
    let dev = model::find_device(&st.snap, iface).cloned();

    // Connection elevated card
    let is_wifi = dev.as_ref().map(|d| d.kind == "wifi").unwrap_or(false);
    let conn_h = sc(if is_wifi { 220.0 } else { 184.0 }, scale);
    let conn_r = Rect::new(pad, pad, iw, conn_h);
    draw::draw_groupbox(surf, text, conn_r, "Connection", pal.page, scale, 0, h, pal);

    let mut rows: Vec<(&str, String)> = Vec::new();
    if let Some(ref d) = dev {
        let on = d.state == K::ACTIVATED;
        rows.push((
            "IPv4 Connectivity:",
            if on {
                model::ip_connectivity_text(d, 4).into()
            } else {
                "No network access".into()
            },
        ));
        rows.push((
            "IPv6 Connectivity:",
            if on {
                model::ip_connectivity_text(d, 6).into()
            } else {
                "No network access".into()
            },
        ));
        let media = if on {
            "Enabled".to_string()
        } else if d.disabled {
            "Disabled".to_string()
        } else {
            model::device_state_text(d)
        };
        rows.push(("Media State:", media));
        if is_wifi {
            let ap = d.networks.iter().find(|n| n.connected);
            rows.push(("SSID:", ap.map(|a| a.ssid.clone()).unwrap_or_default()));
            rows.push((
                "Signal Quality:",
                ap.map(|a| format!("{}%", a.strength)).unwrap_or_default(),
            ));
        }
        let elapsed = st.status_started.elapsed().as_secs_f64();
        let dur = if on {
            d.age
                .map(|a| linkinfo::duration_text(Some(a + elapsed)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        rows.push(("Duration:", dur));
        rows.push((
            "Speed:",
            if on {
                model::speed_text(d.speed)
            } else {
                String::new()
            },
        ));
    } else {
        rows.push(("Media State:", "The adapter is gone".to_string()));
    }

    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let mut ry = conn_r.y + sc(34.0, scale);
    let col2_x = conn_r.x + sc(166.0, scale);
    for (k, v) in &rows {
        surf.draw_text(
            text,
            conn_r.x + sc(14.0, scale),
            ry + asc,
            col2_x - sc(6.0, scale),
            k,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        surf.draw_text(
            text,
            col2_x,
            ry + asc,
            conn_r.x + conn_r.w - sc(12.0, scale),
            v,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        ry += sc(21.0, scale);
    }
    let det_r = Rect::new(
        conn_r.x + sc(14.0, scale),
        conn_r.y + conn_h - sc(40.0, scale),
        pill_btn_width(text, "Details…", 118.0, scale),
        sc(28.0, scale),
    );
    let det_en = dev.as_ref().map(|d| d.state == K::ACTIVATED).unwrap_or(false);
    draw::draw_button(
        surf, text, det_r, "Details…", det_en, is_hovered(st, det_r), false, scale, 0, h, pal,
    );
    if det_en {
        push_hit(
            st,
            det_r,
            HitAction::StatusOpenDetails(iface.to_string()),
            CursorKind::Pointer,
        );
    }

    // Activity elevated card
    let act_y = conn_r.y + conn_h + sc(12.0, scale);
    let act_h = sc(108.0, scale);
    let act_r = Rect::new(pad, act_y, iw, act_h);
    draw::draw_groupbox(surf, text, act_r, "Activity", pal.page, scale, 0, h, pal);

    let live_stats = dev
        .as_ref()
        .map(|d| {
            let live = linkinfo::stats(if d.ip_iface.is_empty() {
                &d.iface
            } else {
                &d.ip_iface
            });
            if live.rx_bytes.is_some() || live.tx_bytes.is_some() {
                live
            } else {
                d.stats.clone()
            }
        })
        .unwrap_or_default();

    let sent_col = act_r.x + iw - sc(144.0, scale);
    let recv_col = act_r.x + iw - sc(16.0, scale);
    let ay0 = act_r.y + sc(34.0, scale);
    surf.draw_text(
        text,
        act_r.x + sc(14.0, scale),
        ay0 + sc(22.0, scale) + asc,
        sent_col,
        "Bytes:",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    surf.draw_text(
        text,
        act_r.x + sc(14.0, scale),
        ay0 + sc(44.0, scale) + asc,
        sent_col,
        "Packets:",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let mut draw_right = |rx: i32, y_pos: i32, s: &str, col: Rgb| {
        let lay = text.layout_line(s, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            rx - lay.width_phys,
            y_pos + asc,
            rx + 2,
            s,
            12.0,
            scale,
            FontRole::UiRegular,
            col,
        );
    };
    draw_right(sent_col, ay0, "Sent", pal.text_dim);
    draw_right(recv_col, ay0, "Received", pal.text_dim);
    draw_right(
        sent_col,
        ay0 + sc(22.0, scale),
        &model::format_num(live_stats.tx_bytes.unwrap_or(0)),
        pal.text,
    );
    draw_right(
        recv_col,
        ay0 + sc(22.0, scale),
        &model::format_num(live_stats.rx_bytes.unwrap_or(0)),
        pal.text,
    );
    draw_right(
        sent_col,
        ay0 + sc(44.0, scale),
        &model::format_num(live_stats.tx_packets.unwrap_or(0)),
        pal.text,
    );
    draw_right(
        recv_col,
        ay0 + sc(44.0, scale),
        &model::format_num(live_stats.rx_packets.unwrap_or(0)),
        pal.text,
    );

    // Action buttons: Properties | Disable | Diagnose
    let brow_y = act_r.y + act_h + sc(14.0, scale);
    let b_w = sc(102.0, scale);
    let p_r = Rect::new(pad, brow_y, b_w, btn_h);
    let d_r = Rect::new(p_r.x + b_w + sc(8.0, scale), brow_y, b_w, btn_h);
    let g_r = Rect::new(d_r.x + b_w + sc(8.0, scale), brow_y, b_w, btn_h);
    let has_prof = dev
        .as_ref()
        .and_then(|d| model::profile_for_device(&st.snap, d))
        .is_some();
    let can_dis = st.gate.is_none()
        && dev
            .as_ref()
            .map(|d| d.managed && !d.disabled)
            .unwrap_or(false);
    draw::draw_button(
        surf, text, p_r, "Properties", has_prof, is_hovered(st, p_r), false, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, d_r, "Disable", can_dis, is_hovered(st, d_r), false, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, g_r, "Diagnose", dev.is_some(), is_hovered(st, g_r), false, scale, 0, h, pal,
    );
    if has_prof {
        push_hit(st, p_r, HitAction::StatusOpenProps(iface.to_string()), CursorKind::Pointer);
    }
    if can_dis {
        push_hit(st, d_r, HitAction::StatusDisable(iface.to_string()), CursorKind::Pointer);
    }
    if dev.is_some() {
        push_hit(st, g_r, HitAction::StatusDiagnose(iface.to_string()), CursorKind::Pointer);
    }

    // Close primary pill
    let close_r = Rect::new(w - pad - sc(96.0, scale), h - sc(44.0, scale), sc(96.0, scale), btn_h);
    draw::draw_button(
        surf, text, close_r, "Close", true, is_hovered(st, close_r), true, scale, 0, h, pal,
    );
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_details_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let line_t = sc(1.0, scale).max(1);
    let head_y = draw_section_title(
        surf,
        text,
        pad,
        pad,
        w - 2 * pad,
        0,
        h,
        "Network Connection Details",
        scale,
        pal,
    );

    let list_y = head_y + sc(2.0, scale);
    let list_h = (h - list_y - sc(56.0, scale)).max(80);
    let list_w = w - 2 * pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, list_y, list_w, list_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let hdr_h = sc(28.0, scale);
    let hdr_r = ModernTokens::radius_px(pal.tok.r_card, list_w, hdr_h * 2, scale);
    draw::fill_rounded_rect_clipped(
        surf,
        pad + line_t,
        list_y + line_t,
        list_w - 2 * line_t,
        hdr_h,
        hdr_r,
        list_y,
        list_y + hdr_h,
        pal.card2,
    );
    surf.fill_rect(pad + line_t, list_y + hdr_h, list_w - 2 * line_t, line_t, pal.border);

    let col0_w = sc(224.0, scale);
    let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiBold).ascent_phys;
    surf.draw_text(
        text,
        pad + sc(12.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + col0_w,
        "Property",
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );
    surf.draw_text(
        text,
        pad + col0_w + sc(8.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + list_w - sc(12.0, scale),
        "Value",
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );

    let rows = model::find_device(&st.snap, iface)
        .map(model::detail_rows)
        .unwrap_or_else(|| vec![("The adapter is gone".into(), String::new())]);
    let row_h = sc(24.0, scale);
    let clip_top = list_y + hdr_h + line_t;
    let clip_bot = list_y + list_h - line_t;
    let sb_w = sc(10.0, scale);
    st.viewport_h = (clip_bot - clip_top).max(1);
    st.content_h = (rows.len() as i32) * row_h + sc(8.0, scale);

    let mut ry = clip_top + sc(4.0, scale) - st.scroll_y;
    let r_asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
    for (k, v) in &rows {
        draw::draw_text_clipped(
            surf,
            text,
            pad + sc(12.0, scale),
            ry + sc(4.0, scale) + r_asc,
            pad + col0_w - sc(4.0, scale),
            clip_top,
            clip_bot,
            k,
            11.8,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw::draw_text_clipped(
            surf,
            text,
            pad + col0_w + sc(8.0, scale),
            ry + sc(4.0, scale) + r_asc,
            pad + list_w - sb_w - sc(8.0, scale),
            clip_top,
            clip_bot,
            v,
            11.8,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        ry += row_h;
    }

    let sb_rect = Rect::new(pad + list_w - sb_w - sc(2.0, scale), clip_top, sb_w, st.viewport_h);
    if let Some(thumb) = draw::draw_scrollbar(
        surf,
        sb_rect.x,
        sb_rect.y,
        sb_rect.w,
        sb_rect.h,
        st.content_h,
        st.scroll_y,
        st.scroll_dragging || is_hovered(st, sb_rect),
        scale,
        pal,
    ) {
        st.scroll_track = sb_rect;
        st.scroll_thumb = Some(thumb);
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let copy_r = Rect::new(pad, by, pill_btn_width(text, "Copy", 88.0, scale), btn_h);
    let close_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), btn_h);
    draw::draw_button(surf, text, copy_r, "Copy", true, is_hovered(st, copy_r), false, scale, 0, h, pal);
    draw::draw_button(surf, text, close_r, "Close", true, is_hovered(st, close_r), true, scale, 0, h, pal);
    push_hit(st, copy_r, HitAction::DetailsCopy, CursorKind::Pointer);
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_properties_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    profile_path: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let pane_w = w - 2 * pad;
    let pane_h = (h - pad - sc(56.0, scale)).max(200);
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, pad, pane_w, pane_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let ix = pad + sc(16.0, scale);
    let iw = pane_w - sc(32.0, scale);
    let mut y = pad + sc(16.0, scale);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiBold).ascent_phys;

    surf.draw_text(
        text,
        ix,
        y + asc,
        ix + iw,
        "Connect using:",
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    y += sc(22.0, scale);

    let prof = model::find_profile(&st.snap, profile_path).cloned();
    let dev = model::device_of_profile(&st.snap, profile_path).cloned();
    let slot = dev
        .as_ref()
        .map(|d| icons::adapter_slot(d, None))
        .unwrap_or("network.adapter-other");
    if let Some(pix) = icons_cache.get(
        slot,
        sc(28.0, scale) as u32,
        ensure_visible_on_bg(pal.accent, pal.card, 3.5),
    ) {
        surf.blit_icon(ix, y, pix);
    }
    let using_txt = if let Some(ref d) = dev {
        if d.description.is_empty() {
            d.iface.clone()
        } else {
            format!("{}  ({})", d.description, d.iface)
        }
    } else {
        prof.as_ref()
            .filter(|p| !p.interface.is_empty())
            .map(|p| p.interface.clone())
            .unwrap_or_else(|| "any matching adapter".to_string())
    };
    let u_elided = text.elide_right(&using_txt, iw - sc(38.0, scale), 12.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        ix + sc(38.0, scale),
        y + sc(7.0, scale) + asc,
        ix + iw,
        &u_elided,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    y += sc(36.0, scale);

    let btn_h = sc(28.0, scale);
    let has_link = prof
        .as_ref()
        .and_then(|p| K::link_section(&p.prof_type))
        .is_some();
    if has_link {
        let cw = pill_btn_width(text, "Configure…", 112.0, scale);
        let cfg_r = Rect::new(ix + iw - cw, y, cw, btn_h);
        draw::draw_button(
            surf, text, cfg_r, "Configure…", true, is_hovered(st, cfg_r), false, scale, 0, h, pal,
        );
        push_hit(st, cfg_r, HitAction::PropsOpenConfigure, CursorKind::Pointer);
        y += btn_h + sc(10.0, scale);
    }

    surf.draw_text(
        text,
        ix,
        y + asc,
        ix + iw,
        "This connection uses the following items:",
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    y += sc(22.0, scale);

    let list_h = sc(124.0, scale);
    let lr = ModernTokens::radius_px(pal.tok.r_input, iw, list_h, scale);
    draw::fill_rounded_rect_clipped(surf, ix, y, iw, list_h, lr, 0, h, pal.card2);
    draw::stroke_rounded_rect_clipped(
        surf,
        ix,
        y,
        iw,
        list_h,
        lr,
        sc(1.0, scale).max(1),
        0,
        h,
        pal.border,
    );

    let pe = st.props_edit.clone();
    let is_eth = prof
        .as_ref()
        .map(|p| p.prof_type == "802-3-ethernet")
        .unwrap_or(true);
    let sel_idx = pe.as_ref().map(|e| e.selected_item).unwrap_or(0);
    let mut iy = y + sc(6.0, scale);
    for (idx, &(key, label, _desc)) in K::PROP_ITEMS.iter().enumerate() {
        if key == "lldp" && !is_eth {
            continue;
        }
        let r = Rect::new(ix + sc(4.0, scale), iy, iw - sc(8.0, scale), sc(30.0, scale));
        let rr = ModernTokens::radius_px(8, r.w, r.h, scale);
        if idx == sel_idx {
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rr, 0, h, pal.tile_sel);
            draw::stroke_rounded_rect_clipped(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                rr,
                sc(1.0, scale).max(1),
                0,
                h,
                pal.tile_sel_line,
            );
        }
        let checked = pe
            .as_ref()
            .map(|e| match idx {
                0 => e.ipv4_enabled,
                1 => e.ipv6_enabled,
                _ => e.lldp_enabled,
            })
            .unwrap_or(idx < 2);
        let cb_r = draw::draw_checkbox(
            surf,
            text,
            r.x + sc(8.0, scale),
            r.y + sc(3.0, scale),
            label,
            checked,
            true,
            scale,
            0,
            h,
            pal,
        );
        let box_only = Rect::new(cb_r.x, cb_r.y, sc(22.0, scale), cb_r.h);
        push_hit(st, r, HitAction::PropsSelectItem(idx), CursorKind::Pointer);
        push_hit(st, box_only, HitAction::PropsToggleItem(idx), CursorKind::Pointer);
        iy += sc(32.0, scale);
    }
    y += list_h + sc(10.0, scale);

    let pw = pill_btn_width(text, "Properties", 104.0, scale);
    let prop_btn = Rect::new(ix + iw - pw, y, pw, btn_h);
    let can_item_props = sel_idx < 2;
    draw::draw_button(
        surf,
        text,
        prop_btn,
        "Properties",
        can_item_props,
        is_hovered(st, prop_btn),
        false,
        scale,
        0,
        h,
        pal,
    );
    if can_item_props {
        push_hit(st, prop_btn, HitAction::PropsOpenItem(sel_idx), CursorKind::Pointer);
    }
    y += btn_h + sc(10.0, scale);

    // Description sub-card
    let desc_h = sc(68.0, scale);
    let desc_r = Rect::new(ix, y, iw, desc_h);
    let dr = ModernTokens::radius_px(pal.tok.r_input, desc_r.w, desc_r.h, scale);
    draw::fill_rounded_rect_clipped(surf, desc_r.x, desc_r.y, desc_r.w, desc_r.h, dr, 0, h, pal.card2);
    draw::stroke_rounded_rect_clipped(
        surf,
        desc_r.x,
        desc_r.y,
        desc_r.w,
        desc_r.h,
        dr,
        sc(1.0, scale).max(1),
        0,
        h,
        pal.border,
    );
    let desc_txt = K::PROP_ITEMS.get(sel_idx).map(|x| x.2).unwrap_or("");
    draw::draw_wrapped_text(
        surf,
        text,
        desc_r.x + sc(12.0, scale),
        desc_r.y + sc(10.0, scale),
        iw - sc(24.0, scale),
        0,
        h,
        desc_txt,
        11.6,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    y += desc_h + sc(12.0, scale);

    let auto_on = pe.as_ref().map(|e| e.autoconnect).unwrap_or(true);
    let met_on = pe.as_ref().map(|e| e.metered).unwrap_or(false);
    let ac_r = draw::draw_checkbox(
        surf, text, ix, y, "Connect automatically", auto_on, true, scale, 0, h, pal,
    );
    push_hit(st, ac_r, HitAction::PropsToggleAutoConnect, CursorKind::Pointer);
    y += ac_r.h + sc(4.0, scale);
    let mt_r = draw::draw_checkbox(
        surf, text, ix, y, "Set as metered connection", met_on, true, scale, 0, h, pal,
    );
    push_hit(st, mt_r, HitAction::PropsToggleMetered, CursorKind::Pointer);

    // OK / Cancel pills
    let fbtn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let can_ok = st.gate.is_none();
    let cancel_r = Rect::new(w - pad - sc(94.0, scale), by, sc(94.0, scale), fbtn_h);
    let ok_r = Rect::new(cancel_r.x - sc(102.0, scale), by, sc(94.0, scale), fbtn_h);
    draw::draw_button(surf, text, ok_r, "OK", can_ok, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(
        surf, text, cancel_r, "Cancel", true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_ok {
        push_hit(st, ok_r, HitAction::PropsOk, CursorKind::Pointer);
    }
    push_hit(
        st,
        cancel_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_ip_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    _profile_path: &str,
    fam: u8,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let mut y = pad;
    let iw = w - 2 * pad;

    y = draw::draw_wrapped_text(
        surf,
        text,
        pad,
        y,
        iw,
        0,
        h,
        "Settings can come from the network automatically. Otherwise enter the values your network uses (ask whoever runs the network).",
        11.8,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    y += sc(12.0, scale);

    let Some(ie) = st.ip_edit.clone() else {
        return;
    };

    // Card 1: IP Address settings
    let box_h = sc(182.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, box_h), 0, h, scale, &pal.tok);
    let mut iy = y + sc(12.0, scale);
    let auto_lbl = if fam == 4 {
        "Obtain an IP address automatically"
    } else {
        "Obtain an IPv6 address automatically"
    };
    let man_lbl = if fam == 4 {
        "Use the following IP address:"
    } else {
        "Use the following IPv6 address:"
    };
    let r1 = draw::draw_radio(
        surf, text, pad + sc(14.0, scale), iy, auto_lbl, ie.form.auto, true, scale, 0, h, pal,
    );
    push_hit(st, r1, HitAction::IpSetAuto(true), CursorKind::Pointer);
    iy += r1.h + sc(4.0, scale);
    let r2 = draw::draw_radio(
        surf, text, pad + sc(14.0, scale), iy, man_lbl, !ie.form.auto, true, scale, 0, h, pal,
    );
    push_hit(st, r2, HitAction::IpSetAuto(false), CursorKind::Pointer);
    iy += r2.h + sc(10.0, scale);

    let fx = pad + sc(172.0, scale);
    let fw = iw - sc(188.0, scale);
    let fh = sc(28.0, scale);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let man = !ie.form.auto;
    let ip_fields = [
        (
            if fam == 4 {
                "IP address:"
            } else {
                "IPv6 address:"
            },
            &ie.addr_text,
            FieldId::IpAddr,
            "address0",
        ),
        (
            if fam == 4 {
                "Subnet mask:"
            } else {
                "Subnet prefix length:"
            },
            &ie.mask_text,
            FieldId::IpMask,
            "prefix0",
        ),
        ("Default gateway:", &ie.gw_text, FieldId::IpGateway, "gateway"),
    ];
    for (lbl, val, fid, err_key) in ip_fields {
        surf.draw_text(
            text,
            pad + sc(16.0, scale),
            iy + sc(6.0, scale) + asc,
            fx - sc(6.0, scale),
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            if man { pal.text } else { pal.text_dim },
        );
        let fr = Rect::new(fx, iy, fw, fh);
        let bad = ie
            .problems
            .iter()
            .any(|p| p.field == err_key && p.level == "error");
        draw::draw_text_field(
            surf,
            text,
            fr,
            val,
            "",
            st.focused_field == Some(fid.clone()),
            man,
            bad,
            false,
            scale,
            0,
            h,
            pal,
        );
        if man {
            push_hit(st, fr, HitAction::FocusField(fid), CursorKind::Text);
        }
        iy += sc(34.0, scale);
    }
    y += box_h + sc(12.0, scale);

    // Card 2: DNS Server settings
    let box2_h = sc(148.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, box2_h), 0, h, scale, &pal.tok);
    let mut dy = y + sc(12.0, scale);
    let d1 = draw::draw_radio(
        surf,
        text,
        pad + sc(14.0, scale),
        dy,
        "Obtain DNS server address automatically",
        ie.form.dns_auto,
        !man,
        scale,
        0,
        h,
        pal,
    );
    if !man {
        push_hit(st, d1, HitAction::IpSetDnsAuto(true), CursorKind::Pointer);
    }
    dy += d1.h + sc(4.0, scale);
    let d2 = draw::draw_radio(
        surf,
        text,
        pad + sc(14.0, scale),
        dy,
        "Use the following DNS server addresses:",
        !ie.form.dns_auto,
        true,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, d2, HitAction::IpSetDnsAuto(false), CursorKind::Pointer);
    dy += d2.h + sc(10.0, scale);

    let dman = !ie.form.dns_auto;
    let dns_fields = [
        ("Preferred DNS server:", &ie.dns1_text, FieldId::IpDns1, "dns0"),
        ("Alternate DNS server:", &ie.dns2_text, FieldId::IpDns2, "dns1"),
    ];
    for (lbl, val, fid, err_key) in dns_fields {
        surf.draw_text(
            text,
            pad + sc(16.0, scale),
            dy + sc(6.0, scale) + asc,
            fx - sc(6.0, scale),
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            if dman { pal.text } else { pal.text_dim },
        );
        let fr = Rect::new(fx, dy, fw, fh);
        let bad = ie
            .problems
            .iter()
            .any(|p| p.field == err_key && p.level == "error");
        draw::draw_text_field(
            surf,
            text,
            fr,
            val,
            "",
            st.focused_field == Some(fid.clone()),
            dman,
            bad,
            false,
            scale,
            0,
            h,
            pal,
        );
        if dman {
            push_hit(st, fr, HitAction::FocusField(fid), CursorKind::Text);
        }
        dy += sc(34.0, scale);
    }
    y += box2_h + sc(10.0, scale);

    let vr = draw::draw_checkbox(
        surf,
        text,
        pad,
        y,
        "Validate settings upon exit",
        ie.validate_after,
        true,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, vr, HitAction::IpToggleValidate, CursorKind::Pointer);
    y += vr.h + sc(6.0, scale);

    for p in ie.problems.iter().take(2) {
        let col = if p.level == "error" {
            pal.error_text
        } else {
            pal.warn_text
        };
        y = draw::draw_wrapped_text(
            surf,
            text,
            pad,
            y,
            iw,
            0,
            h - sc(50.0, scale),
            &p.text,
            11.5,
            scale,
            FontRole::UiRegular,
            col,
        );
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let adv_w = pill_btn_width(text, "Advanced…", 104.0, scale);
    let adv_r = Rect::new(pad, by, adv_w, btn_h);
    draw::draw_button(
        surf, text, adv_r, "Advanced…", true, is_hovered(st, adv_r), false, scale, 0, h, pal,
    );
    push_hit(st, adv_r, HitAction::IpOpenAdvanced, CursorKind::Pointer);
    let cancel_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), btn_h);
    let ok_r = Rect::new(cancel_r.x - sc(100.0, scale), by, sc(92.0, scale), btn_h);
    let can_ok = st.gate.is_none();
    draw::draw_button(surf, text, ok_r, "OK", can_ok, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(
        surf, text, cancel_r, "Cancel", true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_ok {
        push_hit(st, ok_r, HitAction::IpOk, CursorKind::Pointer);
    }
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_configure_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    _profile_path: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let iw = w - 2 * pad;
    let Some(pe) = st.props_edit.clone() else {
        return;
    };

    let card_h = (h - pad - sc(56.0, scale)).max(180);
    draw::draw_card_clipped(surf, Rect::new(pad, pad, iw, card_h), 0, h, scale, &pal.tok);

    let ix = pad + sc(16.0, scale);
    let ciw = iw - sc(32.0, scale);
    let mut y = pad + sc(16.0, scale);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let fx = ix + sc(136.0, scale);
    let fw = ciw - sc(136.0, scale);
    let fh = sc(30.0, scale);

    surf.draw_text(
        text,
        ix,
        y + sc(7.0, scale) + asc,
        fx,
        "Speed & Duplex:",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let sp_lbl = K::LINK_CHOICES
        .get(pe.speed_idx)
        .map(|(_, l)| *l)
        .unwrap_or("Leave as the driver sets it");
    let sp_r = Rect::new(fx, y, fw, fh);
    draw::draw_dropdown(
        surf, text, sp_r, sp_lbl, true, is_hovered(st, sp_r), scale, 0, h, pal,
    );
    push_hit(st, sp_r, HitAction::ConfigCycleSpeed, CursorKind::Pointer);
    y += sc(38.0, scale);

    let wol_r = draw::draw_checkbox(
        surf, text, ix, y, "Wake on magic packet", pe.wol_magic, true, scale, 0, h, pal,
    );
    push_hit(st, wol_r, HitAction::ConfigToggleWol, CursorKind::Pointer);
    y += sc(34.0, scale);

    surf.draw_text(
        text,
        ix,
        y + sc(7.0, scale) + asc,
        fx,
        "MTU (bytes):",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let mtu_r = Rect::new(fx, y, fw, fh);
    draw::draw_text_field(
        surf,
        text,
        mtu_r,
        &pe.mtu_text,
        "Automatic",
        st.focused_field == Some(FieldId::ConfigMtu),
        true,
        false,
        false,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, mtu_r, HitAction::FocusField(FieldId::ConfigMtu), CursorKind::Text);
    y += sc(38.0, scale);

    surf.draw_text(
        text,
        ix,
        y + sc(7.0, scale) + asc,
        fx,
        "Network address:",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let mac_r = Rect::new(fx, y, fw, fh);
    draw::draw_text_field(
        surf,
        text,
        mac_r,
        &pe.mac_text,
        "Not present (use the adapter's own)",
        st.focused_field == Some(FieldId::ConfigMac),
        true,
        false,
        false,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, mac_r, HitAction::FocusField(FieldId::ConfigMac), CursorKind::Text);
    y += sc(40.0, scale);

    y = draw::draw_wrapped_text(
        surf,
        text,
        ix,
        y,
        ciw,
        0,
        h,
        "A wrong speed or duplex setting can stop the link from working: the countdown after OK puts the old settings back if nothing answers.",
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    if !pe.config_err.is_empty() {
        y += sc(6.0, scale);
        draw::draw_wrapped_text(
            surf, text, ix, y, ciw, 0, h, &pe.config_err, 11.6, scale, FontRole::UiRegular,
            pal.error_text,
        );
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let cancel_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), btn_h);
    let ok_r = Rect::new(cancel_r.x - sc(100.0, scale), by, sc(92.0, scale), btn_h);
    draw::draw_button(surf, text, ok_r, "OK", true, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(
        surf, text, cancel_r, "Cancel", true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    push_hit(st, ok_r, HitAction::ConfigOk, CursorKind::Pointer);
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_diagnose_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let iw = w - 2 * pad;
    let line_t = sc(1.0, scale).max(1);

    let (v_status, v_text) = diagnose::verdict(&st.diag_rows);
    let y_after = draw_section_title(surf, text, pad, pad, iw, 0, h, &v_text, scale, pal);

    let list_y = y_after + sc(4.0, scale);
    let list_h = (h - list_y - sc(58.0, scale)).max(80);
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, list_y, iw, list_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let hdr_h = sc(28.0, scale);
    let hdr_r = ModernTokens::radius_px(pal.tok.r_card, iw, hdr_h * 2, scale);
    draw::fill_rounded_rect_clipped(
        surf,
        pad + line_t,
        list_y + line_t,
        iw - 2 * line_t,
        hdr_h,
        hdr_r,
        list_y,
        list_y + hdr_h,
        pal.card2,
    );
    surf.fill_rect(pad + line_t, list_y + hdr_h, iw - 2 * line_t, line_t, pal.border);

    let col0_w = sc(150.0, scale);
    let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiBold).ascent_phys;
    surf.draw_text(
        text,
        pad + sc(12.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + col0_w,
        "Check",
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );
    surf.draw_text(
        text,
        pad + col0_w + sc(8.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + iw,
        "Result",
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );

    let ic_sz = sc(16.0, scale) as u32;
    let r_asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let mut ry = list_y + hdr_h + sc(8.0, scale);
    for r in &st.diag_rows {
        let (slot, col) = match r.status.as_str() {
            "ok" => ("network.ok", pal.green),
            "fail" => ("network.fail", pal.red),
            "warn" => ("network.warning", pal.yellow),
            _ => ("network.ok", pal.text_dim),
        };
        if let Some(pix) = icons_cache.get(slot, ic_sz, col) {
            surf.blit_icon(pad + sc(12.0, scale), ry + sc(2.0, scale), pix);
        }
        surf.draw_text(
            text,
            pad + sc(34.0, scale),
            ry + sc(3.0, scale) + r_asc,
            pad + col0_w - sc(4.0, scale),
            &r.check,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let msg = if !r.advice.is_empty() && r.status != "ok" {
            format!("{}\n{}", r.text, r.advice)
        } else {
            r.text.clone()
        };
        let end_y = draw::draw_wrapped_text(
            surf,
            text,
            pad + col0_w + sc(8.0, scale),
            ry + sc(2.0, scale),
            iw - col0_w - sc(18.0, scale),
            list_y + hdr_h,
            list_y + list_h - sc(4.0, scale),
            &msg,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        ry = end_y.max(ry + sc(26.0, scale)) + sc(4.0, scale);
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let again_r = Rect::new(pad, by, pill_btn_width(text, "Check again", 112.0, scale), btn_h);
    let rec_r = Rect::new(
        again_r.x + again_r.w + sc(8.0, scale),
        by,
        pill_btn_width(text, "Try reconnecting", 136.0, scale),
        btn_h,
    );
    let close_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), btn_h);
    let can_rec = st.gate.is_none() && v_status != "ok";
    draw::draw_button(
        surf, text, again_r, "Check again", true, is_hovered(st, again_r), true, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, rec_r, "Try reconnecting", can_rec, is_hovered(st, rec_r), false, scale, 0, h,
        pal,
    );
    draw::draw_button(
        surf, text, close_r, "Close", true, is_hovered(st, close_r), false, scale, 0, h, pal,
    );
    push_hit(st, again_r, HitAction::DiagnoseAgain(iface.to_string()), CursorKind::Pointer);
    if can_rec {
        push_hit(st, rec_r, HitAction::DiagnoseReconnect(iface.to_string()), CursorKind::Pointer);
    }
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_reset_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(20.0, scale);
    let iw = w - 2 * pad;
    let mut y = draw_page_header(
        surf,
        text,
        pad,
        pad,
        iw,
        0,
        h,
        "Network reset",
        "Remove saved network profiles and return to clean defaults",
        scale,
        pal,
    );

    let pl = actions::reset_plan(&st.snap);
    let box_y = y;
    let box_pad = sc(16.0, scale);
    let text_x = pad + sc(56.0, scale);
    let text_w = iw - sc(72.0, scale);

    let mut inner_h = sc(26.0, scale);
    let steps_txt = pl
        .steps
        .iter()
        .map(|s| format!("• {s}"))
        .collect::<Vec<_>>()
        .join("\n");
    inner_h +=
        draw::measure_wrapped_height(text, &steps_txt, text_w, 12.0, scale, FontRole::UiRegular)
            + sc(8.0, scale);
    let del_names: String = pl
        .delete
        .iter()
        .take(8)
        .map(|p| p.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let del_line = if del_names.is_empty() {
        String::new()
    } else {
        format!(
            "Deleted: {del_names}{}",
            if pl.delete.len() > 8 { " …" } else { "" }
        )
    };
    if !del_line.is_empty() {
        inner_h +=
            draw::measure_wrapped_height(text, &del_line, text_w, 12.0, scale, FontRole::UiRegular)
                + sc(8.0, scale);
    }
    let pw_txt = actions::passwords_text(&pl.passwords);
    inner_h += draw::measure_wrapped_height(text, &pw_txt, text_w, 12.0, scale, FontRole::UiBold)
        + sc(8.0, scale);
    let note_txt = "The connection drops for a moment. Every connection is saved first, without its password. For 60 seconds you can keep the result or go back: then everything comes back as it was, passwords included (held in memory for that minute only, never written to disk). Later the saved copy can be restored from here, without passwords.";
    inner_h +=
        draw::measure_wrapped_height(text, note_txt, text_w, 11.6, scale, FontRole::UiRegular)
            + box_pad * 2;

    draw::draw_card_tinted_clipped(
        surf,
        Rect::new(pad, box_y, iw, inner_h),
        pal.red_bg,
        pal.red_line,
        0,
        h,
        scale,
        &pal.tok,
    );
    if let Some(pix) = icons_cache.get(
        "network.warning",
        sc(30.0, scale) as u32,
        ensure_visible_on_bg(pal.red, pal.red_bg, 3.5),
    ) {
        surf.blit_icon(
            pad + sc(14.0, scale),
            box_y + sc(16.0, scale),
            pix,
        );
    }

    let mut cy = box_y + box_pad;
    let hlay = text.layout_line(
        "This starts the network settings from scratch",
        14.2,
        scale,
        FontRole::UiBold,
    );
    surf.draw_text(
        text,
        text_x,
        cy + hlay.ascent_phys,
        text_x + text_w,
        "This starts the network settings from scratch",
        14.2,
        scale,
        FontRole::UiBold,
        ensure_visible_on_bg(pal.red, pal.red_bg, 4.5),
    );
    cy += hlay.line_height_phys + sc(8.0, scale);
    cy = draw::draw_wrapped_text(
        surf, text, text_x, cy, text_w, 0, h, &steps_txt, 12.0, scale, FontRole::UiRegular, pal.text,
    ) + sc(8.0, scale);
    if !del_line.is_empty() {
        cy = draw::draw_wrapped_text(
            surf, text, text_x, cy, text_w, 0, h, &del_line, 12.0, scale, FontRole::UiRegular,
            pal.text,
        ) + sc(8.0, scale);
    }
    cy = draw::draw_wrapped_text(
        surf, text, text_x, cy, text_w, 0, h, &pw_txt, 12.0, scale, FontRole::UiBold, pal.text,
    ) + sc(8.0, scale);
    draw::draw_wrapped_text(
        surf, text, text_x, cy, text_w, 0, h, note_txt, 11.6, scale, FontRole::UiRegular,
        pal.text_dim,
    );

    y = box_y + inner_h + sc(14.0, scale);
    y = draw::draw_wrapped_text(
        surf,
        text,
        pad,
        y,
        iw,
        0,
        h,
        &format!("Type {} to confirm:", actions::RESET_WORD),
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    ) + sc(6.0, scale);

    let wf_r = Rect::new(pad, y, iw, sc(32.0, scale));
    draw::draw_text_field(
        surf,
        text,
        wf_r,
        &st.reset_word,
        actions::RESET_WORD,
        st.focused_field == Some(FieldId::ResetWord),
        st.gate.is_none(),
        false,
        false,
        scale,
        0,
        h,
        pal,
    );
    if st.gate.is_none() {
        push_hit(st, wf_r, HitAction::FocusField(FieldId::ResetWord), CursorKind::Text);
    }
    y += wf_r.h + sc(8.0, scale);
    if let Some(ref g) = st.gate {
        draw::draw_wrapped_text(
            surf, text, pad, y, iw, 0, h, g, 11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let cancel_r = Rect::new(w - pad - sc(98.0, scale), by, sc(98.0, scale), btn_h);
    let go_r = Rect::new(cancel_r.x - sc(114.0, scale), by, sc(106.0, scale), btn_h);
    let can_go = st.gate.is_none()
        && st.snap.running
        && st.reset_word.trim() == actions::RESET_WORD;
    draw::draw_danger_button(
        surf, text, go_r, "Reset now", can_go, is_hovered(st, go_r), scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, cancel_r, "Cancel", true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_go {
        push_hit(st, go_r, HitAction::ResetConfirm, CursorKind::Pointer);
    }
    push_hit(
        st,
        cancel_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_overview_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let box_w = w - 2 * pad;
    let box_h = (h - pad - sc(56.0, scale)).max(80);
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, pad, box_w, box_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let txt = model::overview_text(&st.snap);
    let sb_w = sc(12.0, scale);
    let clip_top = pad + sc(4.0, scale);
    let clip_bot = pad + box_h - sc(4.0, scale);
    st.viewport_h = (clip_bot - clip_top).max(1);
    let end_y = draw::draw_wrapped_text(
        surf,
        text,
        pad + sc(14.0, scale),
        pad + sc(14.0, scale) - st.scroll_y,
        box_w - sc(28.0, scale) - sb_w,
        clip_top,
        clip_bot,
        &txt,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    st.content_h = (end_y - (pad + sc(14.0, scale) - st.scroll_y)) + sc(24.0, scale);
    let sb_rect = Rect::new(pad + box_w - sb_w - sc(2.0, scale), clip_top, sb_w, st.viewport_h);
    if let Some(thumb) = draw::draw_scrollbar(
        surf,
        sb_rect.x,
        sb_rect.y,
        sb_rect.w,
        sb_rect.h,
        st.content_h,
        st.scroll_y,
        st.scroll_dragging || is_hovered(st, sb_rect),
        scale,
        pal,
    ) {
        st.scroll_track = sb_rect;
        st.scroll_thumb = Some(thumb);
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let copy_r = Rect::new(pad, by, pill_btn_width(text, "Copy", 88.0, scale), btn_h);
    let close_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), btn_h);
    draw::draw_button(surf, text, copy_r, "Copy", true, is_hovered(st, copy_r), false, scale, 0, h, pal);
    draw::draw_button(surf, text, close_r, "Close", true, is_hovered(st, close_r), true, scale, 0, h, pal);
    push_hit(st, copy_r, HitAction::OverviewCopy, CursorKind::Pointer);
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_keep_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(18.0, scale);
    let iw = w - 2 * pad;
    let card_h = (h - pad - sc(56.0, scale)).max(110);
    draw::draw_card_clipped(surf, Rect::new(pad, pad, iw, card_h), 0, h, scale, &pal.tok);

    let ix = pad + sc(16.0, scale);
    let ciw = iw - sc(32.0, scale);
    let is_reset = st.pending.as_ref().map(|p| p.is_reset).unwrap_or(false);
    let title = if is_reset {
        "Keep the reset network settings?"
    } else {
        "Keep these network settings?"
    };
    let mut y = draw_section_title(surf, text, ix, pad + sc(14.0, scale), ciw, 0, h, title, scale, pal);
    let name = st
        .pending
        .as_ref()
        .map(|p| p.profile_id.as_str())
        .unwrap_or("the connection");
    let body = if is_reset {
        "The network settings were reset. If this computer can reach the network, choose Keep changes. Without an answer every saved connection comes back as it was.".to_string()
    } else {
        format!(
            "The new settings of \"{name}\" are in use. If this computer can still reach the network, choose Keep changes. Without an answer the previous settings come back."
        )
    };
    y = draw::draw_wrapped_text(
        surf, text, ix, y, ciw, 0, h, &body, 12.0, scale, FontRole::UiRegular, pal.text,
    ) + sc(10.0, scale);
    let cnt = format!(
        "Reverting in {} second{}",
        st.keep_left_secs,
        if st.keep_left_secs == 1 { "" } else { "s" }
    );
    let cnt_w = draw::measure_status_pill_w(text, &cnt, true, scale);
    draw::draw_status_pill(
        surf,
        text,
        Rect::new(ix, y, cnt_w, sc(24.0, scale)),
        &cnt,
        pal.yellow_bg,
        pal.yellow_line,
        ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
        Some(pal.yellow),
        scale,
        0,
        h,
    );
    y += sc(30.0, scale);
    if let Some(ref p) = st.pending {
        if p.checkpoint.is_none() {
            let note = format!(
                "Without a NetworkManager rollback point ({}) the previous settings are put back by this window.",
                if p.note.is_empty() { "none was made" } else { &p.note }
            );
            draw::draw_wrapped_text(
                surf, text, ix, y, ciw, 0, h, &note, 11.4, scale, FontRole::UiRegular, pal.text_dim,
            );
        }
    }
    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let rev_r = Rect::new(w - pad - sc(98.0, scale), by, sc(98.0, scale), btn_h);
    let keep_r = Rect::new(
        rev_r.x - sc(134.0, scale),
        by,
        sc(126.0, scale),
        btn_h,
    );
    draw::draw_button(
        surf, text, keep_r, "Keep changes", true, is_hovered(st, keep_r), true, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, rev_r, "Revert", true, is_hovered(st, rev_r), false, scale, 0, h, pal,
    );
    push_hit(st, keep_r, HitAction::KeepChanges, CursorKind::Pointer);
    push_hit(st, rev_r, HitAction::RevertChanges, CursorKind::Pointer);
}

#[allow(clippy::too_many_arguments)]
fn render_advanced_ip_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    _profile_path: &str,
    fam: u8,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = (w - 2 * pad).max(160);
    let btn_h = sc(28.0, scale);
    let footer_h = sc(54.0, scale);
    let clip_top = 0;
    let clip_bot = (h - footer_h).max(60);
    let mut y = pad - st.scroll_y;
    let Some(ie) = st.ip_edit.clone() else {
        return;
    };

    // Card 1: Additional IP addresses (multi-IP)
    let extra_addrs: Vec<(usize, String, u32)> = ie
        .form
        .addresses
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, (a, p))| (i, a.clone(), *p))
        .collect();
    let c1_rows_h = (extra_addrs.len().max(1) as i32) * sc(26.0, scale);
    let c1_h = sc(40.0, scale) + c1_rows_h + sc(42.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, c1_h), clip_top, clip_bot, scale, &pal.tok);
    let mut cy = draw_section_title(
        surf,
        text,
        pad + pad,
        y + sc(12.0, scale),
        iw - 2 * pad,
        clip_top,
        clip_bot,
        &format!("Additional IPv{fam} addresses"),
        scale,
        pal,
    );
    if extra_addrs.is_empty() {
        draw::draw_wrapped_text(
            surf, text, pad + pad, cy, iw - 2 * pad, clip_top, clip_bot,
            if ie.form.auto {
                "Additional addresses apply when Manual IP mode is selected."
            } else {
                "No additional IP addresses yet."
            },
            11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
        cy += sc(26.0, scale);
    } else {
        let rm_w = pill_btn_width(text, "Remove", 74.0, scale);
        for (idx, addr, pfx) in &extra_addrs {
            let line = format!("{addr}/{pfx}");
            let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
            draw::draw_text_clipped(
                surf, text, pad + pad, cy + sc(4.0, scale) + asc,
                pad + iw - pad - rm_w - sc(8.0, scale), clip_top, clip_bot,
                &line, 11.8, scale, FontRole::UiRegular, pal.text,
            );
            let rm_r = Rect::new(pad + iw - pad - rm_w, cy, rm_w, sc(22.0, scale));
            draw::draw_button(
                surf, text, rm_r, "Remove", true, is_hovered_clipped(st, rm_r, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            push_hit_clipped(st, rm_r, clip_top, clip_bot, HitAction::AdvIpRemoveAddr(*idx), CursorKind::Pointer);
            cy += sc(26.0, scale);
        }
    }
    cy += sc(6.0, scale);
    let add_w = pill_btn_width(text, "Add", 66.0, scale);
    let mask_w = sc(124.0, scale);
    let addr_w = (iw - 2 * pad - add_w - mask_w - sc(16.0, scale)).max(90);
    let ar = Rect::new(pad + pad, cy, addr_w, btn_h);
    let mr = Rect::new(ar.x + ar.w + sc(8.0, scale), cy, mask_w, btn_h);
    let ab = Rect::new(mr.x + mr.w + sc(8.0, scale), cy, add_w, btn_h);
    let man = !ie.form.auto;
    draw::draw_text_field(
        surf, text, ar, &st.adv_ip_extra_addr,
        if fam == 4 { "e.g. 192.0.2.50" } else { "e.g. fd00::50" },
        st.focused_field == Some(FieldId::AdvIpExtraAddr), man, false, false,
        scale, clip_top, clip_bot, pal,
    );
    draw::draw_text_field(
        surf, text, mr, &st.adv_ip_extra_mask,
        if fam == 4 { "255.255.255.0" } else { "64" },
        st.focused_field == Some(FieldId::AdvIpExtraMask), man, false, false,
        scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, ab, "Add", man, is_hovered_clipped(st, ab, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    if man {
        push_hit_clipped(st, ar, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpExtraAddr), CursorKind::Text);
        push_hit_clipped(st, mr, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpExtraMask), CursorKind::Text);
        push_hit_clipped(st, ab, clip_top, clip_bot, HitAction::AdvIpAddAddr, CursorKind::Pointer);
    }
    y += c1_h + sc(12.0, scale);

    // Card 2: Static routes
    let c2_rows_h = (ie.form.routes.len().max(1) as i32) * sc(26.0, scale);
    let c2_h = sc(40.0, scale) + c2_rows_h + sc(42.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, c2_h), clip_top, clip_bot, scale, &pal.tok);
    let mut ry = draw_section_title(
        surf, text, pad + pad, y + sc(12.0, scale), iw - 2 * pad, clip_top, clip_bot,
        "Static routes", scale, pal,
    );
    if ie.form.routes.is_empty() {
        draw::draw_wrapped_text(
            surf, text, pad + pad, ry, iw - 2 * pad, clip_top, clip_bot,
            "No static routes configured.", 11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
        ry += sc(26.0, scale);
    } else {
        let rm_w = pill_btn_width(text, "Remove", 74.0, scale);
        for (idx, rt) in ie.form.routes.iter().enumerate() {
            let via = if rt.next_hop.is_empty() {
                String::new()
            } else {
                format!(" via {}", rt.next_hop)
            };
            let met = if rt.metric >= 0 {
                format!(" metric {}", rt.metric)
            } else {
                String::new()
            };
            let line = format!("{}/{}{via}{met}", rt.dest, rt.prefix);
            let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
            draw::draw_text_clipped(
                surf, text, pad + pad, ry + sc(4.0, scale) + asc,
                pad + iw - pad - rm_w - sc(8.0, scale), clip_top, clip_bot,
                &line, 11.8, scale, FontRole::UiRegular, pal.text,
            );
            let rm_r = Rect::new(pad + iw - pad - rm_w, ry, rm_w, sc(22.0, scale));
            draw::draw_button(
                surf, text, rm_r, "Remove", true, is_hovered_clipped(st, rm_r, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            push_hit_clipped(st, rm_r, clip_top, clip_bot, HitAction::AdvIpRemoveRoute(idx), CursorKind::Pointer);
            ry += sc(26.0, scale);
        }
    }
    ry += sc(6.0, scale);
    let rw = (iw - 2 * pad - add_w - sc(8.0, scale)).max(100);
    let rfield = Rect::new(pad + pad, ry, rw, btn_h);
    let rbtn = Rect::new(rfield.x + rfield.w + sc(8.0, scale), ry, add_w, btn_h);
    draw::draw_text_field(
        surf, text, rfield, &st.adv_ip_route_input,
        if fam == 4 { "10.0.0.0/8 via 192.0.2.1 metric 100" } else { "fd00::/8 via fe80::1" },
        st.focused_field == Some(FieldId::AdvIpRoute), true, false, false,
        scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, rbtn, "Add", true, is_hovered_clipped(st, rbtn, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, rfield, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpRoute), CursorKind::Text);
    push_hit_clipped(st, rbtn, clip_top, clip_bot, HitAction::AdvIpAddRoute, CursorKind::Pointer);
    y += c2_h + sc(12.0, scale);

    // Card 3: DNS search domains & Route metric
    let c3_h = sc(122.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, c3_h), clip_top, clip_bot, scale, &pal.tok);
    let mut dy = draw_section_title(
        surf, text, pad + pad, y + sc(12.0, scale), iw - 2 * pad, clip_top, clip_bot,
        "DNS search domains & interface metric", scale, pal,
    );
    let lbl_w = sc(152.0, scale);
    let fx = pad + pad + lbl_w;
    let fw = (iw - 2 * pad - lbl_w).max(100);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    draw::draw_text_clipped(
        surf, text, pad + pad, dy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
        clip_top, clip_bot, "DNS search domains:", 12.0, scale, FontRole::UiRegular, pal.text,
    );
    let sr = Rect::new(fx, dy, fw, btn_h);
    draw::draw_text_field(
        surf, text, sr, &st.adv_ip_search_text, "corp.local, example.org",
        st.focused_field == Some(FieldId::AdvIpSearch), true, false, false,
        scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, sr, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpSearch), CursorKind::Text);
    dy += btn_h + sc(10.0, scale);

    draw::draw_text_clipped(
        surf, text, pad + pad, dy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
        clip_top, clip_bot, "Interface route metric:", 12.0, scale, FontRole::UiRegular, pal.text,
    );
    let mr2 = Rect::new(fx, dy, fw.min(sc(160.0, scale)), btn_h);
    draw::draw_text_field(
        surf, text, mr2, &st.adv_ip_metric_text, "Automatic (-1)",
        st.focused_field == Some(FieldId::AdvIpMetric), true, false, false,
        scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, mr2, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpMetric), CursorKind::Text);
    y += c3_h + sc(8.0, scale);

    if !st.adv_ip_err.is_empty() {
        y = draw::draw_wrapped_text(
            surf, text, pad, y, iw, clip_top, clip_bot, &st.adv_ip_err,
            11.5, scale, FontRole::UiRegular, pal.error_text,
        );
    }
    st.content_h = (y + st.scroll_y + pad).max(clip_bot);
    st.viewport_h = clip_bot;

    // Footer bar
    surf.fill_rect(0, h - footer_h, w, footer_h, pal.dialog);
    surf.fill_rect(0, h - footer_h, w, sc(1.0, scale).max(1), pal.border);
    let fbh = sc(30.0, scale);
    let by = h - footer_h + (footer_h - fbh) / 2;
    let cancel_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), fbh);
    let ok_r = Rect::new(cancel_r.x - sc(100.0, scale), by, sc(92.0, scale), fbh);
    draw::draw_button(surf, text, ok_r, "OK", true, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(surf, text, cancel_r, "Cancel", true, is_hovered(st, cancel_r), false, scale, 0, h, pal);
    push_hit(st, ok_r, HitAction::AdvIpOk, CursorKind::Pointer);
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_known_networks_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = (w - 2 * pad).max(180);
    let footer_h = sc(54.0, scale);
    let clip_top = 0;
    let clip_bot = (h - footer_h).max(80);
    let mut y = pad - st.scroll_y;
    let ro = st.gate.is_some();

    let mut saved: Vec<_> = st
        .snap
        .profiles
        .iter()
        .filter(|p| p.kind == "wifi" && !p.hotspot)
        .cloned()
        .collect();
    saved.sort_by(|a, b| a.id.to_lowercase().cmp(&b.id.to_lowercase()));

    let row_h = sc(48.0, scale);
    let list_h = sc(42.0, scale) + (saved.len().max(1) as i32) * row_h + sc(8.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, list_h), clip_top, clip_bot, scale, &pal.tok);
    let mut ry = draw_section_title(
        surf, text, pad + pad, y + sc(12.0, scale), iw - 2 * pad, clip_top, clip_bot,
        &format!("Known Wi-Fi networks ({})", saved.len()), scale, pal,
    );
    if saved.is_empty() {
        draw::draw_wrapped_text(
            surf, text, pad + pad, ry, iw - 2 * pad, clip_top, clip_bot,
            "No saved Wi-Fi networks yet.", 12.0, scale, FontRole::UiRegular, pal.text_dim,
        );
    } else {
        let btn_h = sc(26.0, scale);
        let qr_w = pill_btn_width(text, "Show QR", 84.0, scale);
        let fgt_w = pill_btn_width(text, "Forget", 74.0, scale);
        let ac_w = sc(116.0, scale);
        for p in &saved {
            let ssid = p.ssid.as_deref().unwrap_or(&p.id);
            let sec = p.security.as_deref().unwrap_or("saved");
            let r = Rect::new(pad + sc(8.0, scale), ry, iw - sc(16.0, scale), row_h - sc(4.0, scale));
            let is_sel = st.known_selected_path.as_deref() == Some(p.path.as_str());
            if is_sel {
                let rad = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
                draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rad, clip_top, clip_bot, pal.tile_sel);
            }
            let fgt_r = Rect::new(r.x + r.w - fgt_w - sc(6.0, scale), r.y + (r.h - btn_h) / 2, fgt_w, btn_h);
            let qr_r = Rect::new(fgt_r.x - qr_w - sc(6.0, scale), fgt_r.y, qr_w, btn_h);
            let ac_x = qr_r.x - ac_w - sc(6.0, scale);

            let n_lay = text.layout_line(ssid, 12.4, scale, FontRole::UiBold);
            let s_lay = text.layout_line(sec, 11.0, scale, FontRole::UiRegular);
            let ty = r.y + (r.h - (n_lay.line_height_phys + s_lay.line_height_phys + sc(2.0, scale))) / 2;
            draw::draw_text_clipped(
                surf, text, r.x + sc(10.0, scale), ty + n_lay.ascent_phys, ac_x - sc(6.0, scale),
                clip_top, clip_bot, ssid, 12.4, scale, FontRole::UiBold, pal.text,
            );
            draw::draw_text_clipped(
                surf, text, r.x + sc(10.0, scale),
                ty + n_lay.line_height_phys + sc(2.0, scale) + s_lay.ascent_phys,
                ac_x - sc(6.0, scale), clip_top, clip_bot, sec, 11.0, scale, FontRole::UiRegular, pal.text_dim,
            );

            let ac_r = draw::draw_checkbox(
                surf, text, ac_x, r.y + (r.h - sc(22.0, scale)) / 2,
                "Auto-connect", p.autoconnect, !ro, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, qr_r, "Show QR", !ro, is_hovered_clipped(st, qr_r, clip_top, clip_bot),
                is_sel, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, fgt_r, "Forget", !ro, is_hovered_clipped(st, fgt_r, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            if !ro {
                push_hit_clipped(st, ac_r, clip_top, clip_bot, HitAction::KnownToggleAuto(p.path.clone()), CursorKind::Pointer);
                push_hit_clipped(st, qr_r, clip_top, clip_bot, HitAction::KnownShowQr(p.path.clone()), CursorKind::Pointer);
                push_hit_clipped(st, fgt_r, clip_top, clip_bot, HitAction::KnownForget(p.path.clone()), CursorKind::Pointer);
            }
            ry += row_h;
        }
    }
    y += list_h + sc(12.0, scale);

    if !st.known_qr_err.is_empty() {
        y = draw::draw_wrapped_text(
            surf, text, pad, y, iw, clip_top, clip_bot, &st.known_qr_err,
            11.8, scale, FontRole::UiRegular, pal.error_text,
        );
        y += sc(10.0, scale);
    }

    // QR code & password card
    if let (Some(info), Some(mat)) = (st.known_qr_info.clone(), st.known_qr_matrix.clone()) {
        let n = mat.len() as i32;
        let quiet = 4i32;
        let target_px = sc(168.0, scale).max(120);
        let mod_px = (target_px / (n + 2 * quiet).max(1)).max(2);
        let qr_side = (n + 2 * quiet) * mod_px;
        let card_h = (qr_side + 2 * pad).max(sc(184.0, scale));
        draw::draw_card_clipped(surf, Rect::new(pad, y, iw, card_h), clip_top, clip_bot, scale, &pal.tok);

        // Crisp black-on-white QR code matrix with quiet zone
        let qx = pad + pad;
        let qy = y + (card_h - qr_side) / 2;
        draw::fill_rect_clipped(surf, qx, qy, qr_side, qr_side, clip_top, clip_bot, (255, 255, 255));
        for (r_idx, row) in mat.iter().enumerate() {
            for (c_idx, &dark) in row.iter().enumerate() {
                if dark {
                    draw::fill_rect_clipped(
                        surf,
                        qx + (c_idx as i32 + quiet) * mod_px,
                        qy + (r_idx as i32 + quiet) * mod_px,
                        mod_px,
                        mod_px,
                        clip_top,
                        clip_bot,
                        (0, 0, 0),
                    );
                }
            }
        }

        let tx = qx + qr_side + sc(18.0, scale);
        let tw = (pad + iw - pad - tx).max(100);
        let mut ty = draw_section_title(
            surf, text, tx, y + pad, tw, clip_top, clip_bot,
            &format!("Scan to join \"{}\"", info.ssid), scale, pal,
        );
        let sec_line = if info.hidden {
            format!("Security: {} · Hidden network", info.security)
        } else {
            format!("Security: {}", info.security)
        };
        let pw_line = if info.password.is_empty() {
            format!("Open network (no password)\n{sec_line}")
        } else {
            format!("Password: {}\n{sec_line}", info.password)
        };
        ty = draw::draw_wrapped_text(
            surf, text, tx, ty, tw, clip_top, clip_bot, &pw_line,
            12.2, scale, FontRole::UiBold, pal.text,
        );
        ty += sc(6.0, scale);
        ty = draw::draw_wrapped_text(
            surf, text, tx, ty, tw, clip_top, clip_bot,
            "Point your phone camera at this QR code to connect automatically.",
            11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
        if !info.password.is_empty() {
            ty += sc(12.0, scale);
            let cp_r = Rect::new(tx, ty, pill_btn_width(text, "Copy password", 124.0, scale), sc(28.0, scale));
            draw::draw_button(
                surf, text, cp_r, "Copy password", true, is_hovered_clipped(st, cp_r, clip_top, clip_bot),
                true, scale, clip_top, clip_bot, pal,
            );
            push_hit_clipped(st, cp_r, clip_top, clip_bot, HitAction::KnownCopyPw, CursorKind::Pointer);
        }
        y += card_h + sc(12.0, scale);
    }

    st.content_h = (y + st.scroll_y + pad).max(clip_bot);
    st.viewport_h = clip_bot;

    surf.fill_rect(0, h - footer_h, w, footer_h, pal.dialog);
    surf.fill_rect(0, h - footer_h, w, sc(1.0, scale).max(1), pal.border);
    let fbh = sc(30.0, scale);
    let by = h - footer_h + (footer_h - fbh) / 2;
    let close_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), fbh);
    draw::draw_button(surf, text, close_r, "Close", true, is_hovered(st, close_r), true, scale, 0, h, pal);
    push_hit(st, close_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_regdomain_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = (w - 2 * pad).max(180);
    let footer_h = sc(54.0, scale);
    let clip_top = 0;
    let clip_bot = (h - footer_h).max(80);
    let mut y = pad;

    let cur_sum = st
        .wifi_reg
        .as_ref()
        .map(regdomain::summary)
        .unwrap_or_else(|| "Unknown".to_string());
    let intro = format!("Current regulatory domain: {cur_sum}\n{}", regdomain::CHANGE_HOW);
    y = draw::draw_wrapped_text(
        surf, text, pad, y, iw, clip_top, clip_bot, &intro,
        11.8, scale, FontRole::UiRegular, pal.text_dim,
    );
    y += sc(12.0, scale);

    let cols = 3i32;
    let gap = sc(8.0, scale);
    let item_h = sc(30.0, scale);
    let rows = (regdomain::COUNTRIES.len() as i32 + cols - 1) / cols;
    let card_h = pad + rows * (item_h + gap) + pad;
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, card_h), clip_top, clip_bot, scale, &pal.tok);
    let cell_w = ((iw - 2 * pad - (cols - 1) * gap) / cols).max(80);
    for (idx, &(code, name)) in regdomain::COUNTRIES.iter().enumerate() {
        let r_i = (idx as i32) / cols;
        let c_i = (idx as i32) % cols;
        let rx = pad + pad + c_i * (cell_w + gap);
        let ry = y + pad + r_i * (item_h + gap);
        let rect = Rect::new(rx, ry, cell_w, item_h);
        let selected = st.wifi_reg_selected == code;
        let lbl = format!("{code} · {name}");
        draw::draw_button(
            surf, text, rect, &lbl, true, is_hovered_clipped(st, rect, clip_top, clip_bot),
            selected, scale, clip_top, clip_bot, pal,
        );
        push_hit_clipped(
            st, rect, clip_top, clip_bot, HitAction::RegDomainSelect(code.to_string()), CursorKind::Pointer,
        );
    }

    surf.fill_rect(0, h - footer_h, w, footer_h, pal.dialog);
    surf.fill_rect(0, h - footer_h, w, sc(1.0, scale).max(1), pal.border);
    let fbh = sc(30.0, scale);
    let by = h - footer_h + (footer_h - fbh) / 2;
    let cancel_r = Rect::new(w - pad - sc(92.0, scale), by, sc(92.0, scale), fbh);
    let apply_r = Rect::new(cancel_r.x - sc(106.0, scale), by, sc(98.0, scale), fbh);
    let can_apply = st.wifi_reg_helper && st.gate.is_none();
    draw::draw_button(
        surf, text, apply_r, "Apply", can_apply, is_hovered(st, apply_r), true, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, cancel_r, "Cancel", true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_apply {
        push_hit(st, apply_r, HitAction::RegDomainApply, CursorKind::Pointer);
    }
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

/// Column widths of Network Connections' Details view for a table `avail` pixels wide.
/// The Device name column takes whatever the fixed columns leave (it used to stay at
/// 210 dp and elide long adapter names next to a wide empty strip), down to 120 dp.
pub(crate) fn details_column_widths(avail: i32, scale: f32) -> [i32; 5] {
    let name = sc(200.0, scale);
    let status = sc(160.0, scale);
    let conn = sc(120.0, scale);
    let kind = sc(96.0, scale);
    let dev = (avail - name - status - conn - kind).max(sc(120.0, scale));
    [name, status, dev, conn, kind]
}

#[cfg(test)]
mod details_tests {
    use super::*;

    #[test]
    fn device_name_column_fills_the_table() {
        // 200% scale, the 1840 px wide window: the table is about 1740 px wide.
        let cw = details_column_widths(1740, 2.0);
        assert_eq!(cw.iter().sum::<i32>(), 1740);
        assert!(cw[2] > sc(210.0, 2.0));
        // Narrow table: Device name shrinks but keeps a usable minimum.
        let narrow = details_column_widths(500, 1.0);
        assert_eq!(narrow[2], 120);
        assert_eq!(narrow[0], 200);
    }
}
