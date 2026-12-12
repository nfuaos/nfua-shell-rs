//! Blocked Activity: the last 2000 denials (memory only), newest first.

use nfua_common_rs::text::TextEngine;

use crate::live::{mono_to_clock, BlockedEvent, LiveState};
use crate::theme::{px, Palette};
use crate::tr_tpl_in;
use crate::ui_adv::AdvView;
use crate::ui_draw::{PixelTarget, UiRect};
use crate::ui_live::{words_need, Cell, Col, GuardTable, Measure, Row};

pub const BLOCKED_COLUMNS: &[Col] = &[
    ("time", "Time", "Час", 90, false),
    ("app", "App", "Програма", 200, false),
    ("remote", "Remote address", "Віддалена адреса", 180, false),
    ("host", "Host", "Вузол", 220, false),
    ("port", "Port", "Порт", 64, true),
    ("proto", "Protocol", "Протокол", 76, false),
    ("hook", "Hook", "Етап", 100, false),
    ("rule", "Rule", "Правило", 130, false),
];

/// Columns of the hook and of the reason.
pub const HOOK_COL: usize = 6;
pub const REASON_COL: usize = 7;

pub fn hook_text(h: &str) -> &'static str {
    hook_text_in(nfua_common_rs::i18n::current_locale(), h)
}

pub fn hook_text_in(lang: &str, h: &str) -> &'static str {
    match h {
        "create" => tr_tpl_in(lang, "create", "створення"),
        "connect" => tr_tpl_in(lang, "connect", "з'єднання"),
        _ => tr_tpl_in(lang, "send", "надсилання"),
    }
}

pub fn reason_text(r: &str) -> &'static str {
    reason_text_in(nfua_common_rs::i18n::current_locale(), r)
}

pub fn reason_text_in(lang: &str, r: &str) -> &'static str {
    match r {
        "app" => tr_tpl_in(lang, "App blocked", "Програму заблоковано"),
        "rule" => tr_tpl_in(lang, "Host rule", "Правило вузла"),
        "default" => tr_tpl_in(lang, "Deny by default", "Типово заборонено"),
        "mptcp" => tr_tpl_in(lang, "MPTCP refused", "MPTCP відхилено"),
        _ => tr_tpl_in(lang, "Raw socket", "Сирий сокет"),
    }
}

/// Least physical width of each Blocked Activity column, from the words its cells can hold.
pub fn blocked_cell_needs(lang: &str, scale: f32, m: &mut Measure<'_>) -> Vec<i32> {
    let mut out = vec![0; BLOCKED_COLUMNS.len()];
    let hooks: Vec<&str> = ["create", "connect", "send"].iter().map(|h| hook_text_in(lang, h)).collect();
    out[HOOK_COL] = words_need(&hooks, false, scale, m);
    let reasons: Vec<&str> = ["app", "rule", "default", "mptcp", "raw"].iter().map(|r| reason_text_in(lang, r)).collect();
    out[REASON_COL] = words_need(&reasons, false, scale, m);
    out
}

/// Stable key of an event row.
pub fn event_key(i: usize, e: &BlockedEvent) -> String {
    format!("{}:{}:{}:{i}", e.ts_ns, e.pid, e.rport)
}

impl AdvView {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_blocked<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        live: &LiveState,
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
        let mut evs: Vec<(usize, &BlockedEvent)> = live.events.iter().enumerate().collect();
        let (col, asc) = self.guard.blocked_sort;
        evs.sort_by(|a, b| {
            let (x, y) = (a.1, b.1);
            let o = match col {
                1 => x.app.cmp(&y.app),
                2 => x.remote.cmp(&y.remote),
                4 => x.rport.cmp(&y.rport),
                5 => x.proto.cmp(&y.proto),
                6 => x.hook.cmp(&y.hook),
                7 => x.reason.cmp(&y.reason),
                _ => x.ts_ns.cmp(&y.ts_ns).then(b.0.cmp(&a.0)),
            };
            if asc { o } else { o.reverse() }
        });
        let rows: Vec<Row> = evs
            .into_iter()
            .map(|(i, e)| {
                let key = event_key(i, e);
                let app = if e.app.is_empty() { e.comm.clone() } else { e.app.rsplit('/').next().unwrap_or("").to_string() };
                Row {
                    selected: self.guard.selected_event.as_deref() == Some(key.as_str()),
                    key,
                    cells: vec![
                        Cell::t(mono_to_clock(e.ts_ns)),
                        Cell { square: Some(pal.tok.danger), bold: true, ..Cell::t(app) },
                        Cell::t(e.remote.clone()),
                        Cell::c(live.hosts.get(&e.remote).cloned().unwrap_or_default(), pal.tok.muted),
                        Cell::t(if e.rport > 0 { e.rport.to_string() } else { String::new() }),
                        Cell::t(e.proto.clone()),
                        Cell::t(hook_text(&e.hook)),
                        Cell::t(reason_text(&e.reason)),
                    ],
                    switch: None,
                }
            })
            .collect();
        let table = UiRect::new(x, cy, w, (y + h - cy).max(0));
        let lang = nfua_common_rs::i18n::current_locale();
        let needs = blocked_cell_needs(lang, scale, &mut |t, pt, role| text.measure_width(t, pt, scale, role));
        self.draw_guard_table(surf, text, GuardTable::Blocked, BLOCKED_COLUMNS, &rows, self.guard.blocked_sort, None, &needs, table, scale, pal);
    }
}
