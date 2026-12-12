//! App Network Access: one row per program rule, one-click Allow / Block, host rules, blocked
//! attempts and the health of the program file.

use nfua_common_rs::text::{FontRole, TextEngine};

use crate::live::{mono_to_clock, AppRuleRow, LiveState};
use crate::theme::{px, Palette};
use crate::ui_adv::AdvView;
use crate::ui_draw::{fill_rect_clipped, PixelTarget, UiRect};
use crate::ui_live::{path_cell, switch_need, words_need, Cell, Col, GuardHit, GuardTable, Measure, Row};
use crate::{tr_tpl, tr_tpl_in};

pub const APPS_COLUMNS: &[Col] = &[
    ("app", "App", "Програма", 200, false),
    ("path", "Path", "Шлях", 280, false),
    ("rule", "Rule", "Правило", 190, false),
    ("hosts", "Host/port rules", "Правила вузлів і портів", 170, false),
    ("blocked", "Blocked attempts", "Заблоковані спроби", 130, true),
    ("last", "Last seen", "Остання спроба", 110, false),
    ("identity", "Identity", "Ідентичність", 130, false),
];

/// Column of the Allow/Block switch.
pub const SWITCH_COL: usize = 2;
/// Column of the program file's health.
pub const IDENTITY_COL: usize = 6;

pub fn health_text(h: &str) -> &'static str {
    health_text_in(nfua_common_rs::i18n::current_locale(), h)
}

pub fn health_text_in(lang: &str, h: &str) -> &'static str {
    match h {
        "ok" => tr_tpl_in(lang, "OK", "Гаразд"),
        "replaced" => tr_tpl_in(lang, "Changed on disk", "Змінено на диску"),
        "missing" => tr_tpl_in(lang, "Missing", "Відсутня"),
        "deleted" => tr_tpl_in(lang, "Deleted", "Видалено"),
        _ => "",
    }
}

fn host_rule_label_in(lang: &str) -> &'static str {
    tr_tpl_in(lang, "Host rule", "Правило вузла")
}

/// How a rule recognises its program (`match` of the rule).
pub fn match_text(m: &str) -> &'static str {
    match_text_in(nfua_common_rs::i18n::current_locale(), m)
}

pub fn match_text_in(lang: &str, m: &str) -> &'static str {
    match m {
        "exe+children" => tr_tpl_in(lang, "Program file and the programs it starts", "Файл програми та програми, які вона запускає"),
        _ => tr_tpl_in(lang, "Program file", "Файл програми"),
    }
}

/// Least physical width of each App Network Access column, from the words its cells can hold.
pub fn apps_cell_needs(lang: &str, scale: f32, m: &mut Measure<'_>) -> Vec<i32> {
    let mut out = vec![0; APPS_COLUMNS.len()];
    out[SWITCH_COL] = words_need(&[host_rule_label_in(lang)], false, scale, m).max(switch_need(lang, scale, m));
    let health: Vec<&str> = ["ok", "replaced", "missing", "deleted"].iter().map(|h| health_text_in(lang, h)).collect();
    out[IDENTITY_COL] = words_need(&health, true, scale, m);
    out
}

/// Toolbar buttons of App Network Access: key and label in `lang`. A read-only session gets
/// only Options.
pub fn apps_toolbar_in(lang: &str, can_edit: bool) -> Vec<(&'static str, &'static str)> {
    [
        ("ag_add", "Add app\u{2026}", "Додати програму\u{2026}"),
        ("ag_remove", "Remove", "Видалити"),
        ("ag_options", "Options\u{2026}", "Параметри\u{2026}"),
        ("ag_undo", "Undo last change", "Скасувати останню зміну"),
    ]
    .into_iter()
    .filter(|(key, _, _)| can_edit || *key == "ag_options")
    .map(|(key, en, uk)| (key, tr_tpl_in(lang, en, uk)))
    .collect()
}

/// Physical width the toolbar needs on one row: its buttons and, in a read-only session, the
/// notice after them.
#[cfg(test)]
pub fn apps_toolbar_need(lang: &str, can_edit: bool, scale: f32, m: &mut Measure<'_>) -> i32 {
    let mut end = px(10, scale);
    for (_, l) in apps_toolbar_in(lang, can_edit) {
        end += crate::ui_live::pill_width(l, scale, m) + px(6, scale);
    }
    if !can_edit {
        end += px(8, scale) + m(read_only_label_in(lang), 11.5, FontRole::UiBold);
    }
    end + px(10, scale)
}

fn read_only_label_in(lang: &str) -> &'static str {
    tr_tpl_in(lang, "Read-only session", "Сеанс лише для читання")
}

fn host_rule_text(r: &AppRuleRow) -> String {
    if !r.host_rules {
        return String::new();
    }
    let action = if r.action == "allow" { tr_tpl("allow", "дозволити") } else { tr_tpl("block", "блокувати") };
    let mut parts = vec![action.to_string()];
    if !r.protocol.is_empty() && r.protocol != "any" {
        parts.push(r.protocol.clone());
    }
    if !r.remote_addresses.is_empty() {
        parts.push(r.remote_addresses.join(", "));
    }
    if !r.remote_ports.is_empty() {
        parts.push(format!("{} {}", tr_tpl("port", "порт"), r.remote_ports));
    }
    parts.join(" ")
}

pub fn sorted_rules(live: &LiveState, sort: (usize, bool)) -> Vec<&AppRuleRow> {
    let mut v: Vec<&AppRuleRow> = live.rules.iter().collect();
    v.sort_by(|a, b| {
        let o = match sort.0 {
            1 => a.program.cmp(&b.program),
            2 => a.action.cmp(&b.action),
            3 => a.host_rules.cmp(&b.host_rules),
            4 => a.blocked.cmp(&b.blocked),
            5 => a.last_ns.cmp(&b.last_ns),
            6 => a.health.cmp(&b.health),
            _ => a.display.to_lowercase().cmp(&b.display.to_lowercase()),
        }
        .then_with(|| a.id.cmp(&b.id));
        if sort.1 { o } else { o.reverse() }
    });
    v
}

impl AdvView {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_apps_guard<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        live: &LiveState,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let strip_h = px(28, scale);
        self.draw_guard_status(surf, text, live, UiRect::new(x, y, w, strip_h), scale, pal);
        let mut cy = y + strip_h;
        cy += self.draw_guard_bars(surf, text, live, x, cy, w, scale, pal);
        let tb_h = px(38, scale);
        let tb = UiRect::new(x, cy, w, tb_h);
        fill_rect_clipped(surf, tb, tb, pal.tok.canvas);
        let ph = px(24, scale);
        let py = cy + (tb_h - ph) / 2;
        let mut bx = x + px(10, scale);
        let can = gate.is_none();
        let lang = nfua_common_rs::i18n::current_locale();
        for (key, label) in apps_toolbar_in(lang, can) {
            bx = self.guard_pill(surf, text, bx, py, ph, tb, label, false, GuardHit::Toolbar(key.into()), scale, pal);
        }
        if !can {
            let msg = read_only_label_in(lang);
            crate::ui_draw::draw_text_elided_cy_clipped(surf, text, bx + px(8, scale), cy, tb_h, (x + w - bx).max(0), tb, msg, 11.5, scale, FontRole::UiBold, pal.tok.warning);
        }
        cy += tb_h;
        let rows: Vec<Row> = sorted_rules(live, self.guard.apps_sort)
            .into_iter()
            .map(|r| {
                let mut name = Cell::t(if r.display.is_empty() { r.name.clone() } else { r.display.clone() });
                name.bold = true;
                if r.critical {
                    name.color = Some(pal.tok.danger);
                }
                let rule = if r.host_rules {
                    Cell::c(host_rule_label_in(lang), pal.tok.muted)
                } else {
                    Cell::default()
                };
                let identity = Cell {
                    square: Some(match r.health.as_str() {
                        "ok" => pal.tok.success,
                        "replaced" => pal.tok.warning,
                        _ => pal.tok.danger,
                    }),
                    ..Cell::t(health_text(&r.health))
                };
                let cells = vec![
                    name,
                    path_cell(&r.program, r.health == "deleted", r.health == "replaced", pal),
                    rule,
                    Cell::t(host_rule_text(r)),
                    Cell::t(if r.blocked > 0 { r.blocked.to_string() } else { String::new() }),
                    Cell::t(if r.last_ns > 0 { mono_to_clock(r.last_ns) } else { String::new() }),
                    identity,
                ];
                let verdict = if r.action == "allow" { "allow" } else { "block" };
                Row {
                    key: r.id.clone(),
                    selected: self.guard.selected_rule.as_deref() == Some(r.id.as_str()),
                    switch: (!r.host_rules && can).then(|| (r.program.clone(), verdict.to_string())),
                    cells,
                }
            })
            .collect();
        let table = UiRect::new(x, cy, w, (y + h - cy).max(0));
        let needs = apps_cell_needs(lang, scale, &mut |t, pt, role| text.measure_width(t, pt, scale, role));
        self.draw_guard_table(surf, text, GuardTable::Apps, APPS_COLUMNS, &rows, self.guard.apps_sort, Some(SWITCH_COL), &needs, table, scale, pal);
    }
}
