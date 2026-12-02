//! Keyboard canvas renderer & hit-tester shared by the main window and `--overlay`.
//! Exact 1:1 visual & behavioral port of `nfua_keybinder/view.py`.

use crate::combo::{self, Mods};
use crate::draw::{self, RectF};
use crate::keyboard::{self, KeyDef};
use crate::look::Palette;
use crate::model::{is_shown, Binding, KINDS};
use crate::readers::CollectResult;
use crate::xkb::Keymap;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use std::collections::{BTreeSet, HashMap, HashSet};

pub fn mod_of_key(name: &str) -> Option<&'static str> {
    match name {
        "LCTL" | "RCTL" => Some("ctrl"),
        "LFSH" | "RTSH" => Some("shift"),
        "LALT" | "RALT" => Some("alt"),
        "LWIN" | "RWIN" => Some("super"),
        _ => None,
    }
}

fn special_label(name: &str) -> Option<&'static str> {
    match name {
        "ESC" => Some("Esc"),
        "BKSP" => Some("Backspace"),
        "TAB" => Some("Tab"),
        "CAPS" => Some("Caps Lock"),
        "RTRN" => Some("Enter"),
        "LFSH" | "RTSH" => Some("Shift"),
        "LCTL" | "RCTL" => Some("Ctrl"),
        "LALT" | "RALT" => Some("Alt"),
        "LWIN" | "RWIN" => Some("Super"),
        "COMP" => Some("Menu"),
        "SPCE" => Some(""),
        "PRSC" => Some("PrtSc"),
        "SCLK" => Some("ScrLk"),
        "PAUS" => Some("Pause"),
        "INS" => Some("Insert"),
        "HOME" => Some("Home"),
        "PGUP" => Some("PgUp"),
        "DELE" => Some("Delete"),
        "END" => Some("End"),
        "PGDN" => Some("PgDn"),
        "UP" => Some("↑"),
        "DOWN" => Some("↓"),
        "LEFT" => Some("←"),
        "RGHT" => Some("→"),
        "NMLK" => Some("Num"),
        "KPEN" => Some("Enter"),
        "KPDL" => Some("Del"),
        _ => None,
    }
}

fn extra_short(sym: &str) -> Option<&'static str> {
    match sym {
        "XF86AudioMute" => Some("Mute"),
        "XF86AudioLowerVolume" => Some("Vol −"),
        "XF86AudioRaiseVolume" => Some("Vol +"),
        "XF86AudioPrev" => Some("Prev"),
        "XF86AudioPlay" => Some("Play"),
        "XF86AudioNext" => Some("Next"),
        "XF86AudioStop" => Some("Stop"),
        "XF86Mail" => Some("Mail"),
        "XF86HomePage" => Some("Home"),
        "XF86WWW" => Some("Web"),
        "XF86Display" => Some("Disp"),
        "XF86PowerOff" => Some("Power"),
        "XF86Calculator" => Some("Calc"),
        "XF86Search" => Some("Find"),
        "XF86Explorer" => Some("PC"),
        "XF86Sleep" => Some("Sleep"),
        "XF86AudioMicMute" => Some("Mic"),
        "XF86MonBrightnessUp" => Some("Bri +"),
        "XF86MonBrightnessDown" => Some("Bri −"),
        _ => None,
    }
}

/// Returns `(main_label, small_upper_label)` of a physical key in layout `group`.
pub fn key_label(name: &str, keymap: Option<&Keymap>, group: usize, keysym: Option<&str>) -> (String, String) {
    if let Some(rest) = name.strip_prefix("FK") {
        if let Ok(n) = rest.parse::<u32>() {
            return (format!("F{n}"), String::new());
        }
    }
    if let Some(sp) = special_label(name) {
        return (sp.to_string(), String::new());
    }
    let Some(km) = keymap else {
        return (name.to_string(), String::new());
    };
    if name.starts_with("KP") {
        let c1 = km.char_at(name, 0, 1);
        let c0 = km.char_at(name, 0, 0);
        let chosen = if !c1.is_empty() {
            c1
        } else if !c0.is_empty() {
            c0
        } else {
            name
        };
        return (chosen.to_string(), String::new());
    }
    let sym = keysym
        .or_else(|| km.sym(name, group, 0))
        .or_else(|| km.sym(name, 0, 0));
    if let Some(s) = sym {
        if let Some(short) = extra_short(s) {
            return (short.to_string(), String::new());
        }
    }
    let mut c0 = km.char_at(name, group, 0);
    let mut c1 = km.char_at(name, group, 1);
    if c0.is_empty() && group > 0 {
        c0 = km.char_at(name, 0, 0);
        c1 = km.char_at(name, 0, 1);
    }
    if !c0.is_empty() {
        let up = c0.to_uppercase();
        if up == c1 || (c1.is_empty() && c0.chars().all(|c| c.is_alphabetic())) {
            return (up, String::new());
        }
        return (c0.to_string(), c1.to_string());
    }
    if let Some(s) = sym {
        let t = combo::key_text(Some(s));
        let shown = if t.chars().count() <= 6 {
            t
        } else {
            let cut: String = t.chars().take(5).collect();
            format!("{cut}…")
        };
        return (shown, String::new());
    }
    (name.to_string(), String::new())
}

pub struct KeyboardCanvas {
    pub keys: Vec<KeyDef>,
    pub rects: HashMap<String, RectF>,
    pub board_rect: RectF,
    pub unit: f32,
    pub layer: Mods,
    pub group: usize,
    pub selected_key: Option<String>,
    pub hover_key: Option<String>,
    pub search_keys: HashSet<String>,
    pub see_through: bool,
}

impl KeyboardCanvas {
    pub fn new() -> Self {
        Self {
            keys: keyboard::board(),
            rects: HashMap::new(),
            board_rect: RectF::default(),
            unit: 40.0,
            layer: Mods::new(),
            group: 0,
            selected_key: None,
            hover_key: None,
            search_keys: HashSet::new(),
            see_through: false,
        }
    }

    pub fn sync_keys(&mut self, result: &CollectResult) {
        let mut bound = BTreeSet::new();
        for b in &result.bindings {
            if is_shown(&b.state) {
                for k in &b.keys {
                    bound.insert(k.clone());
                }
            }
        }
        let mut ks = keyboard::board();
        ks.extend(keyboard::extra_strip(result.keymap.as_ref(), &bound));
        self.keys = ks;
    }

    pub fn layout(&mut self, area: RectF, scale: f32) {
        let has_extra = self.keys.iter().any(|k| k.extra);
        let top = if has_extra { keyboard::EXTRA_Y } else { 0.0 };
        let tw = keyboard::WIDTH + 0.6;
        let th = (keyboard::HEIGHT - top) + 0.6;
        let u = (area.w / tw).min(area.h / th).max(8.0);
        let ox = area.x + (area.w - keyboard::WIDTH * u) * 0.5;
        let oy = area.y + (area.h - (keyboard::HEIGHT - top) * u) * 0.5 - top * u;
        self.unit = u;
        let pad = (u * 0.06).max(1.5 * scale);
        self.rects.clear();
        for k in &self.keys {
            self.rects.insert(
                k.name.clone(),
                RectF::new(
                    ox + k.x * u + pad,
                    oy + k.y * u + pad,
                    k.w * u - 2.0 * pad,
                    k.h * u - 2.0 * pad,
                ),
            );
        }
        self.board_rect = RectF::new(
            ox - u * 0.2,
            oy - u * 0.2,
            keyboard::WIDTH * u + u * 0.4,
            keyboard::HEIGHT * u + u * 0.4,
        );
    }

    pub fn key_at(&self, px: f32, py: f32) -> Option<String> {
        for k in &self.keys {
            if let Some(r) = self.rects.get(&k.name) {
                if r.contains(px, py) {
                    return Some(k.name.clone());
                }
            }
        }
        None
    }

    pub fn bindings_on<'a>(result: &'a CollectResult, key: &str, layer: Option<&Mods>) -> Vec<&'a Binding> {
        result
            .bindings
            .iter()
            .filter(|b| {
                b.keys.iter().any(|k| k == key)
                    && is_shown(&b.state)
                    && layer.map(|l| &b.mods == l).unwrap_or(true)
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        area: RectF,
        scale: f32,
        pal: Palette,
        result: &CollectResult,
    ) {
        self.layout(area, scale);
        let u = self.unit;
        if !self.see_through {
            surf.fill_rect(
                area.x as i32,
                area.y as i32,
                area.w as i32,
                area.h as i32,
                pal.bg,
            );
        }
        let board_alpha = if self.see_through { pal.board_alpha } else { 255 };
        draw::fill_rrect(surf, self.board_rect, u * 0.18, pal.board, board_alpha);
        draw::stroke_rrect(
            surf,
            self.board_rect,
            u * 0.18,
            (u * 0.03).max(scale),
            pal.board_line,
            255,
        );

        let keys_clone = self.keys.clone();
        for k in &keys_clone {
            if let Some(&r) = self.rects.get(&k.name) {
                self.paint_key(surf, text, k, r, u, scale, pal, result);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_key(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        k: &KeyDef,
        r: RectF,
        u: f32,
        scale: f32,
        pal: Palette,
        result: &CollectResult,
    ) {
        let rad = u * 0.1;
        let in_layer = Self::bindings_on(result, &k.name, Some(&self.layer));
        let total = Self::bindings_on(result, &k.name, None);
        let mod_k = mod_of_key(&k.name);
        let lit_mod = mod_k.map(|m| self.layer.contains(m)).unwrap_or(false);

        // Cap fill + edge
        if lit_mod {
            // Paint base behind translucent mod fill so it blends cleanly over board
            draw::fill_rrect(surf, r, rad, pal.board, 255);
            draw::fill_rrect(surf, r, rad, pal.layer_mod, 70);
            draw::stroke_rrect(surf, r, rad, (u * 0.04).max(scale), pal.layer_mod, 255);
        } else {
            draw::fill_rrect_vgrad(surf, r, rad, pal.key_top, pal.key_bottom, 255);
            draw::stroke_rrect(surf, r, rad, (u * 0.025).max(scale), pal.key_edge, 255);
        }

        // Diagonal shading for in-layer bindings
        if !in_layer.is_empty() {
            let mut bands: Vec<((u8, u8, u8), usize)> = Vec::new();
            for kind in KINDS {
                let n = in_layer.iter().filter(|b| b.kind == kind).count();
                if n > 0 {
                    bands.push((pal.kind_color(kind), n));
                }
            }
            if !bands.is_empty() {
                draw::fill_rrect_diag_bands(surf, r, rad, &bands, pal.shade_alpha);
                let main_col = bands[0].0;
                let ax = r.x + rad * 0.6;
                let ay = r.bottom() - rad * 0.3;
                let bx = r.right() - rad * 0.3;
                let by = r.y + rad * 0.6;
                for (wdt, alpha) in [
                    (u * 0.12, 40u8),
                    (u * 0.05, 120u8),
                    ((u * 0.02).max(scale), 255u8),
                ] {
                    draw::draw_aa_line(surf, ax, ay, bx, by, wdt, main_col, alpha);
                }
            }
        } else if !total.is_empty() {
            let side = r.w.min(r.h) * 0.28;
            draw::fill_rrect_corner_tri(surf, r, rad, side, pal.text_dim, pal.corner_alpha);
        }

        // Key labels
        let (main_text, small) = key_label(&k.name, result.keymap.as_ref(), self.group, k.keysym.as_deref());
        let inset = u * 0.1;
        let main_lpx = ((u * if main_text.chars().count() <= 2 { 0.26 } else { 0.20 }) / scale).max(6.0);
        let main_col = if lit_mod { pal.layer_mod } else { pal.text };
        let clip_x = (r.right() - inset * 0.5) as i32;

        if !small.is_empty() {
            let sm_lpx = ((u * 0.18) / scale).max(6.0);
            let (sm_asc, _, _) = text.line_metrics(sm_lpx, scale, FontRole::UiRegular);
            let ty = (r.y + inset * 0.6) as i32 + sm_asc;
            surf.draw_text(
                text,
                (r.x + inset) as i32,
                ty,
                clip_x,
                &small,
                sm_lpx,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            let (m_asc, _, _) = text.line_metrics(main_lpx, scale, FontRole::UiRegular);
            let ty2 = (r.y + inset * 0.6 + u * 0.22) as i32 + m_asc;
            surf.draw_text(
                text,
                (r.x + inset) as i32,
                ty2,
                clip_x,
                &main_text,
                main_lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        } else if !main_text.is_empty() {
            let (m_asc, _, _) = text.line_metrics(main_lpx, scale, FontRole::UiRegular);
            let ty = (r.y + inset * 0.6) as i32 + m_asc;
            surf.draw_text(
                text,
                (r.x + inset) as i32,
                ty,
                clip_x,
                &main_text,
                main_lpx,
                scale,
                FontRole::UiRegular,
                main_col,
            );
        }

        // XKB / own remap subtitle (`→ Menu`, `→ Compose`, ...)
        let mut remaps: Vec<&Binding> = result
            .on_key(&k.name, None, &["active"])
            .into_iter()
            .filter(|b| (b.source.id == "xkb" || b.source.id == "remaps") && b.mods.is_empty())
            .collect();
        remaps.sort_by_key(|b| b.source.id != "remaps");
        if let Some(rm) = remaps.first() {
            let to_str = rm.action.get("to").and_then(serde_json::Value::as_str);
            let rm_label = format!("→ {}", combo::key_text(to_str));
            let rm_lpx = ((u * 0.15) / scale).max(6.0);
            let (r_asc, _, _) = text.line_metrics(rm_lpx, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                (r.x + inset) as i32,
                (r.y + r.h * 0.42) as i32 + r_asc,
                clip_x,
                &rm_label,
                rm_lpx,
                scale,
                FontRole::UiRegular,
                pal.remap_text,
            );
        }

        // Layer binding count (bottom-right, bold)
        if !in_layer.is_empty() {
            let cnt_s = in_layer.len().to_string();
            let c_lpx = ((u * 0.27) / scale).max(6.0);
            let cw = text.measure_width(&cnt_s, c_lpx, scale, FontRole::UiBold);
            let (_, desc, _) = text.line_metrics(c_lpx, scale, FontRole::UiBold);
            let cx = (r.right() - inset) as i32 - cw;
            let cy = (r.bottom() - inset * 0.5) as i32 - desc.abs().min(4);
            surf.draw_text(
                text,
                cx,
                cy,
                r.right() as i32,
                &cnt_s,
                c_lpx,
                scale,
                FontRole::UiBold,
                pal.text_count,
            );
        }

        // All-layer total Σn (top-right or bottom-left when label is wide)
        if !total.is_empty() && total.len() != in_layer.len() {
            let sigma = format!("Σ{}", total.len());
            let s_lpx = ((u * 0.15) / scale).max(6.0);
            let label_w = text.measure_width(&main_text, main_lpx, scale, FontRole::UiRegular) as f32;
            let sigma_w = text.measure_width(&sigma, s_lpx, scale, FontRole::UiRegular);
            let (s_asc, s_desc, _) = text.line_metrics(s_lpx, scale, FontRole::UiRegular);
            if inset + label_w + sigma_w as f32 + inset * 1.5 <= r.w {
                surf.draw_text(
                    text,
                    (r.right() - inset) as i32 - sigma_w,
                    (r.y + inset * 0.5) as i32 + s_asc,
                    r.right() as i32,
                    &sigma,
                    s_lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            } else {
                surf.draw_text(
                    text,
                    (r.x + inset) as i32,
                    (r.bottom() - inset * 0.5) as i32 - s_desc.abs().min(3),
                    r.right() as i32,
                    &sigma,
                    s_lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        }

        // Markers: conflict dot & missing (!)
        let has_conflict = result.conflicts.iter().any(|c| {
            c.key == k.name
                && combo::layer_from_text(&c.layer)
                    .map(|m| m == self.layer)
                    .unwrap_or(false)
        });
        if has_conflict {
            let d = u * 0.12;
            draw::fill_circle(
                surf,
                r.x + inset * 0.6 + d * 0.5,
                r.bottom() - inset * 0.6 - d * 0.5,
                d * 0.5,
                pal.conflict,
                255,
            );
        }
        if in_layer.iter().any(|b| b.state == "missing" && b.mods == self.layer) {
            let m_lpx = ((u * 0.22) / scale).max(6.0);
            let (_, m_desc, _) = text.line_metrics(m_lpx, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                (r.x + inset) as i32,
                (r.bottom() - inset * 0.4) as i32 - m_desc.abs().min(3),
                r.right() as i32,
                "!",
                m_lpx,
                scale,
                FontRole::UiBold,
                pal.missing,
            );
        }

        // Outlines: search, hover, selection glow
        if self.search_keys.contains(&k.name) {
            draw::stroke_rrect(surf, r, rad, (u * 0.05).max(scale), pal.search, 255);
        }
        if self.hover_key.as_deref() == Some(k.name.as_str())
            && self.selected_key.as_deref() != Some(k.name.as_str())
        {
            draw::stroke_rrect(surf, r, rad, (u * 0.04).max(scale), pal.hover, 255);
        }
        if self.selected_key.as_deref() == Some(k.name.as_str()) {
            let w_stroke = (u * 0.05).max(1.5 * scale);
            for (grow, alpha) in [(u * 0.12, 40u8), (u * 0.07, 80u8), (0.0f32, 255u8)] {
                draw::stroke_rrect(
                    surf,
                    r.adjusted(-grow, -grow, grow, grow),
                    rad + grow,
                    w_stroke,
                    pal.select,
                    alpha,
                );
            }
        }
    }

    pub fn tooltip_lines(&self, result: &CollectResult, key: &str) -> Vec<((u8, u8, u8), String, String, String)> {
        let mut bs = Self::bindings_on(result, key, None);
        if bs.is_empty() {
            return Vec::new();
        }
        bs.sort_by(|a, b| {
            (a.mods != self.layer, a.mods.len(), a.combo_text())
                .cmp(&(b.mods != self.layer, b.mods.len(), b.combo_text()))
        });
        bs.into_iter()
            .take(14)
            .map(|b| {
                (
                    (0, 0, 0), // caller replaces with pal.kind_color(&b.kind)
                    b.kind.clone(),
                    format!("{} — {}", b.combo_text(), b.label),
                    format!("({})", b.source.label),
                )
            })
            .collect()
    }
}
