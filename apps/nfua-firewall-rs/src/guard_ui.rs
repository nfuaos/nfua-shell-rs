//! App Guard in the window: the live session's life cycle, clicks and actions of the three
//! views, one-click verdicts with their warnings, undo and confirm-or-revert.

use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use nfua_common_rs::i18n;
use serde_json::{json, Value};

use crate::live::{self, ClockMode, LiveFilter, LiveMsg, LiveOpts, LiveOutcome, MonitorWorker, UndoBar};
use crate::ui_adv::AdvNode;
use crate::ui_live::{GuardHit, GuardTable};
use crate::{model, tr_tpl, wake_main_loop, FirewallApp, FwClient, WorkerMsg};

impl FirewallApp {
    /// Read `GetAppGuard` + `ListAppRules` in the background.
    pub(crate) fn spawn_guard_refresh(&mut self) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        self.guard_reads += 1;
        let seq = self.guard_reads;
        thread::spawn(move || {
            let status = client.get_app_guard().map_err(|e| e.message);
            let rules = client.list_app_rules().map_err(|e| e.message);
            let _ = tx.send(WorkerMsg::GuardRead { seq, status, rules });
            wake_main_loop();
        });
    }

    /// The Advanced window is on screen: mapped, viewable and not covered.
    fn adv_viewable(&self) -> bool {
        self.adv_win.as_ref().is_some_and(|w| w.mapped) && !self.adv_obscured && !self.adv_offscreen
    }

    fn live_view_visible(&self) -> bool {
        self.adv_viewable() && self.adv_view.node.needs_monitor()
    }

    /// A guard change whose title becomes the Undo bar once the helper accepted it.
    fn dispatch_guard_change<F>(&mut self, title: String, undo: UndoBar, work: F) -> bool
    where
        F: FnOnce(&FwClient) -> Result<Option<String>, model::ServiceError> + Send + 'static,
    {
        self.start_change(title, None, None, undo, work)
    }

    /// Arm, keep or disarm the 1 Hz clock; open the session when the view appears.
    pub(crate) fn update_clock(&mut self) {
        let mapped = self.adv_win.as_ref().is_some_and(|w| w.mapped);
        let mut want = live::wanted_clock(
            mapped,
            self.adv_obscured || self.adv_offscreen,
            self.adv_view.node.needs_monitor(),
            self.live.paused,
            self.monitor.is_some(),
        );
        if want == ClockMode::Live && self.monitor.is_none() {
            let waiting = self.live.retry_after.is_some_and(|t| t > Instant::now());
            if waiting {
                // Not now: the clock still ticks so the retry comes on its own.
            } else {
                self.start_session();
            }
        }
        if self.adv_win.is_none() && self.monitor.is_some() {
            // The window is gone: close right away, no 10 s grace.
            self.close_session();
            want = ClockMode::Off;
        }
        self.clock.set(want);
        // A desktop switch hides the frame without telling us: watch the root for it, but
        // only while polling, so an idle window takes no wakeups from other windows.
        let watch = want == ClockMode::Live;
        if watch != self.root_watch {
            self.root_watch = watch;
            if let Some(aw) = self.adv_win.as_ref() {
                use x11rb::connection::Connection as _;
                use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask};
                let mask = if watch { EventMask::PROPERTY_CHANGE } else { EventMask::NO_EVENT };
                let _ = self.conn.change_window_attributes(aw.win.root, &ChangeWindowAttributesAux::new().event_mask(mask));
                let _ = self.conn.flush();
            }
        }
        let tick = live::wanted_countdown(self.adv_viewable(), self.adv_view.node.is_guard(), self.live.has_countdown(), want);
        self.countdown.set(if tick { ClockMode::Live } else { ClockMode::Off });
    }

    /// Countdown bars on a view the live clock does not tick for (App Network Access).
    pub(crate) fn on_countdown_tick(&mut self) {
        self.expire_bars();
        self.mark_all_dirty();
    }

    /// Drop a stale Undo bar; once a confirm deadline passed, read the status again (the
    /// helper reverted on its own), so the bar never stays at 0 s.
    fn expire_bars(&mut self) {
        if !self.live.undo_visible() {
            self.live.undo_bar = None;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if self.live.status.pending.as_ref().is_some_and(|p| p.deadline <= now) && self.busy_title.is_none() {
            self.spawn_guard_refresh();
        }
    }

    fn start_session(&mut self) {
        let tx = self.tx.clone();
        let opts = LiveOpts { reverse_dns: self.live.status.reverse_dns, include_loopback: !self.live.hide_loopback };
        self.live_session += 1;
        let session = self.live_session;
        let report: Box<dyn Fn(LiveMsg) + Send> = Box::new(move |m| {
            let _ = tx.send(WorkerMsg::Live(session, m));
            wake_main_loop();
        });
        let mut worker = MonitorWorker::start(self.client.clone(), opts, session, report);
        self.live.reset_session();
        worker.poll(0);
        self.monitor = Some(worker);
        self.spawn_guard_refresh();
    }

    pub(crate) fn close_session(&mut self) {
        if let Some(m) = self.monitor.take() {
            m.close();
        }
        self.live.reset_session();
    }

    pub(crate) fn on_clock_tick(&mut self) {
        match self.clock.mode {
            ClockMode::Live => {
                self.live_ticks += 1;
                if let Some(m) = self.monitor.as_mut() {
                    m.poll(self.live.seq);
                }
                // Status and rule list follow at a slower pace.
                if self.live_ticks.is_multiple_of(10) {
                    self.spawn_guard_refresh();
                }
                // Countdown of the confirm bar and the undo bar.
                if self.live.status.pending.is_some() || self.live.undo_bar.is_some() {
                    self.expire_bars();
                    self.mark_all_dirty();
                }
            }
            ClockMode::Closing => {
                self.close_session();
                self.clock.set(ClockMode::Off);
            }
            ClockMode::Off => {}
        }
    }

    /// A reply of the worker of session `session`; replies of closed sessions are dropped.
    pub(crate) fn on_live_msg(&mut self, session: u64, msg: LiveMsg) {
        let current = self.monitor.as_ref().map(|m| m.session);
        match self.live.take_reply(current, session, msg) {
            LiveOutcome::Applied => {
                if let Some(m) = self.monitor.as_mut() {
                    m.done();
                }
                if self.live_view_visible() {
                    self.mark_all_dirty();
                }
            }
            LiveOutcome::Failed => {
                self.monitor = None;
                self.mark_all_dirty();
            }
            LiveOutcome::Stale | LiveOutcome::Closed => {}
        }
    }

    /// The program a selection in the current view stands for.
    fn selected_program(&self) -> Option<String> {
        match self.adv_view.node {
            AdvNode::Live => {
                let key = self.adv_view.guard.selected_live.as_ref()?;
                match key.strip_prefix("app:") {
                    Some(p) => (!p.is_empty()).then(|| p.to_string()),
                    None => self.live.conns.get(key).map(|c| c.path.clone()).filter(|p| !p.is_empty()),
                }
            }
            AdvNode::AppAccess => {
                let id = self.adv_view.guard.selected_rule.as_ref()?;
                self.live.rules.iter().find(|r| &r.id == id).map(|r| r.program.clone())
            }
            AdvNode::Blocked => {
                let key = self.adv_view.guard.selected_event.as_ref()?;
                self.live
                    .events
                    .iter()
                    .enumerate()
                    .find(|(i, e)| &crate::ui_blocked::event_key(*i, e) == key)
                    .map(|(_, e)| e.app.clone())
                    .filter(|p| p.starts_with('/'))
            }
            _ => None,
        }
    }

    fn display_of(path: &str) -> String {
        let base = path.rsplit('/').next().unwrap_or(path);
        let mut c = base.chars();
        match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => path.to_string(),
        }
    }

    pub(crate) fn handle_guard_hit(&mut self, g: GuardHit) {
        let toggle_sort = |cur: &mut (usize, bool), col: usize| {
            if cur.0 == col {
                cur.1 = !cur.1;
            } else {
                *cur = (col, true);
            }
        };
        match g {
            GuardHit::Sort(GuardTable::Live, c) => toggle_sort(&mut self.adv_view.guard.live_sort, c),
            GuardHit::Sort(GuardTable::Apps, c) => toggle_sort(&mut self.adv_view.guard.apps_sort, c),
            GuardHit::Sort(GuardTable::Blocked, c) => toggle_sort(&mut self.adv_view.guard.blocked_sort, c),
            GuardHit::Row(GuardTable::Live, k) => self.adv_view.guard.selected_live = Some(k),
            GuardHit::Row(GuardTable::Apps, k) => self.adv_view.guard.selected_rule = Some(k),
            GuardHit::Row(GuardTable::Blocked, k) => self.adv_view.guard.selected_event = Some(k),
            GuardHit::Expand(k) => {
                let path = k.strip_prefix("app:").unwrap_or(&k).to_string();
                if !self.live.expanded.remove(&path) {
                    self.live.expanded.insert(path);
                }
            }
            GuardHit::Verdict(program, v) => self.apply_verdict(&program, &v),
            GuardHit::Filter(f) => {
                self.live.filter = f;
                self.adv_view.scroll_y = 0;
            }
            GuardHit::HideLoopback => self.live.hide_loopback = !self.live.hide_loopback,
            GuardHit::Group => self.live.group_by_app = !self.live.group_by_app,
            GuardHit::Pause => self.live.paused = !self.live.paused,
            GuardHit::Search => self.adv_view.search_focused = true,
            GuardHit::Undo => self.handle_guard_action("ag_undo"),
            GuardHit::Confirm(generation) => {
                let title = tr_tpl("Keep these changes?", "Зберегти ці зміни?").to_string();
                self.dispatch_change(title, None, None, move |c| c.confirm_generation(generation).map(|()| None));
            }
            GuardHit::Toolbar(key) => self.handle_guard_action(&key),
        }
    }

    /// One-click allow / block / default, with the warnings the helper knows about.
    fn apply_verdict(&mut self, program: &str, verdict: &str) {
        let uk = i18n::current_locale() == "uk";
        let name = Self::display_of(program);
        if verdict == "block" {
            let info: Value = self
                .client
                .identify_program(program)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            let (critical, interp) = live::identify_warnings(&info, uk);
            if let Some(w) = critical.or(interp) {
                let heading = format!("{} {name}?", tr_tpl("Block", "Заблокувати"));
                if !self.confirm(i18n::tr("NFUA Firewall"), &heading, &w, tr_tpl("Block app", "Заблокувати програму"), true) {
                    return;
                }
            }
        }
        let title = match verdict {
            "block" => format!("{} {name}", tr_tpl("Blocked", "Заблоковано")),
            "allow" => format!("{} {name}", tr_tpl("Allowed", "Дозволено")),
            _ => format!("{} {name}", tr_tpl("Default rule for", "Типове правило для")),
        };
        let (p, v) = (program.to_string(), verdict.to_string());
        self.dispatch_guard_change(title, UndoBar::Show, move |c| c.set_app_verdict(&p, &v, &json!({})).map(|_| None));
    }

    fn open_location(path: &str) {
        if !live::selectable_path(path) {
            return;
        }
        if let Ok(mut child) = Command::new("nfua-explorer")
            .args(["--select", path])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    fn guard_properties(&mut self) {
        let mut lines: Vec<String> = Vec::new();
        let label = |en: &'static str, uk: &'static str| tr_tpl(en, uk);
        let p = live::printable;
        match self.adv_view.node {
            AdvNode::Live => {
                let key = self.adv_view.guard.selected_live.clone().unwrap_or_default();
                if let Some(c) = self.live.conns.get(&key) {
                    let host = self.live.hosts.get(&c.remote).cloned().unwrap_or_default();
                    lines.push(format!("{}: {} (PID {})", label("Process", "Процес"), p(&c.display()), c.pid));
                    lines.push(format!("{}: {}", label("User", "Користувач"), p(&live::LiveState::user_name(c.uid))));
                    lines.push(format!("{}: {} {}:{} \u{2192} {}:{}", label("Connection", "З'єднання"), p(&c.proto), p(&c.local), c.lport, p(&c.remote), c.rport));
                    if !host.is_empty() {
                        lines.push(format!("{}: {}", label("Remote host", "Віддалений вузол"), p(&host)));
                    }
                    lines.push(format!("{}: {}", label("State", "Стан"), p(&crate::ui_live::state_text(&c.state))));
                    lines.push(format!("{}: {}", label("Verdict", "Рішення"), crate::ui_live::verdict_text(&c.verdict)));
                    lines.push(format!("{}: {}", label("Path", "Шлях"), p(&c.path)));
                    if !c.exact {
                        lines.push(label("Owner found from open files (socket older than App Guard).", "Власника знайдено за відкритими файлами (сокет старший за App Guard).").into());
                    }
                } else if let Some(path) = self.selected_program() {
                    lines.push(format!("{}: {}", label("Path", "Шлях"), p(&path)));
                }
            }
            _ => {
                if let Some(r) = self.adv_view.guard.selected_rule.as_ref().and_then(|id| self.live.rules.iter().find(|r| &r.id == id)) {
                    lines.push(format!("{}: {}", label("Rule", "Правило"), p(&r.name)));
                    lines.push(format!("{}: {}", label("Path", "Шлях"), p(&r.program)));
                    lines.push(format!("{}: {}", label("Match", "Відповідність"), crate::ui_apps_guard::match_text(&r.matcher)));
                    lines.push(format!("{}: {}", label("Identity", "Ідентичність"), crate::ui_apps_guard::health_text(&r.health)));
                    lines.push(format!("{}: {}", label("Blocked attempts", "Заблоковані спроби"), r.blocked));
                    if r.loopback {
                        lines.push(label("Also enforced on this PC (loopback).", "Діє також на цьому ПК (loopback).").into());
                    }
                }
            }
        }
        if !lines.is_empty() {
            self.show_alert(tr_tpl("Properties", "Властивості"), &lines.join("\n"), "info");
        }
    }

    /// Actions of the App Guard views (actions pane and toolbars).
    pub(crate) fn handle_guard_action(&mut self, key: &str) {
        match key {
            "ag_pause" => self.live.paused = !self.live.paused,
            "ag_refresh" => self.spawn_guard_refresh(),
            "ag_clear" => self.live.events.clear(),
            "ag_open_location" => {
                if let Some(p) = self.selected_program() {
                    Self::open_location(&p);
                }
            }
            "ag_props" => self.guard_properties(),
            "ag_block" | "ag_allow" => {
                if let Some(p) = self.selected_program() {
                    self.apply_verdict(&p, if key == "ag_block" { "block" } else { "allow" });
                }
            }
            "ag_remove" => {
                if let Some(id) = self.adv_view.guard.selected_rule.clone() {
                    let name = self.live.rules.iter().find(|r| r.id == id).map(|r| r.name.clone()).unwrap_or_default();
                    let title = format!("{} {name}", tr_tpl("Removed", "Видалено"));
                    // Started (not refused): the row goes away with the next read.
                    if self.dispatch_guard_change(title, UndoBar::Show, move |c| c.delete_rules(&[id]).map(|()| None)) {
                        self.adv_view.guard.selected_rule = None;
                    }
                }
            }
            "ag_block_host" | "ag_block_port" => {
                let key_sel = self.adv_view.guard.selected_live.clone().unwrap_or_default();
                let Some(c) = self.live.conns.get(&key_sel).cloned() else { return };
                if c.path.is_empty() {
                    return;
                }
                let name = Self::display_of(&c.path);
                let (fields, what) = if key == "ag_block_host" {
                    (json!({"action": "deny", "remote_addresses": [c.remote.clone()]}), c.remote.clone())
                } else {
                    (
                        json!({"action": "deny", "protocol": c.proto.to_lowercase(), "remote_ports": c.rport.to_string()}),
                        format!("{} {}", c.proto, c.rport),
                    )
                };
                let title = format!("{} {name} \u{2192} {what}", tr_tpl("Blocked", "Заблоковано"));
                let path = c.path.clone();
                self.dispatch_guard_change(title, UndoBar::Show, move |cl| cl.add_app_net_rule(&path, &fields).map(|_| None));
            }
            "ag_close" => {
                let sel = self.adv_view.guard.selected_live.clone().unwrap_or_default();
                let socks: Vec<(u64, u64)> = match sel.strip_prefix("app:") {
                    Some(p) => self.live.conns.values().filter(|c| c.path == p).map(|c| (c.cookie, c.start)).collect(),
                    None => self.live.conns.get(&sel).map(|c| vec![(c.cookie, c.start)]).unwrap_or_default(),
                };
                if socks.is_empty() {
                    return;
                }
                let title = tr_tpl("Close connection", "Розірвати з'єднання").to_string();
                self.dispatch_change(title, None, None, move |c| c.close_connections(&socks).map(|_| None));
            }
            "ag_undo" => {
                let title = tr_tpl("Undo last change", "Скасувати останню зміну").to_string();
                self.dispatch_guard_change(title, UndoBar::Clear, |c| c.undo_app_guard().map(|_| None));
            }
            "ag_add" => {
                let Some(path) = crate::ui_dialogs::browse_for_program() else { return };
                let verdict = if self.live.status.mode == "deny" { "allow" } else { "block" };
                let name = Self::display_of(&path);
                let heading = if verdict == "block" {
                    format!("{} {name}?", tr_tpl("Block internet access for", "Заборонити доступ до інтернету для"))
                } else {
                    format!("{} {name}?", tr_tpl("Allow internet access for", "Дозволити доступ до інтернету для"))
                };
                let body = tr_tpl(
                    "The rule applies to this program file on every network. Connections to this PC itself stay open.",
                    "Правило діє для цього файлу програми в усіх мережах. З'єднання з самим цим ПК лишаються відкритими.",
                );
                if self.confirm(i18n::tr("NFUA Firewall"), &heading, body, tr_tpl("Add app", "Додати програму"), false) {
                    self.apply_verdict(&path, verdict);
                }
            }
            "ag_host_rule" => self.add_host_rule(),
            "ag_options" => self.guard_options_dialog(),
            _ => {}
        }
        self.mark_all_dirty();
    }

    /// The rule editor, for one program: host/CIDR, port and protocol.
    fn add_host_rule(&mut self) {
        let Some(program) = self.selected_program() else { return };
        let gate = self.effective_gate();
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let payload = crate::ui_dialogs::show_rule_editor_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            &mut self.icons,
            &self.state,
            None,
            "out",
            None,
            gate.as_deref(),
            self.scale,
            &self.pal,
            &mut repaint,
        );
        let Some(p) = payload else { return };
        let mut fields = serde_json::Map::new();
        for k in ["name", "action", "protocol", "remote_ports", "remote_addresses", "enabled"] {
            if let Some(v) = p.get(k).filter(|v| !v.is_null() && v.as_str() != Some("")) {
                fields.insert(k.into(), v.clone());
            }
        }
        if fields.get("action").and_then(|a| a.as_str()) == Some("limit") {
            fields.insert("action".into(), json!("deny"));
        }
        let title = format!("{} {}", tr_tpl("Host rule for", "Правило вузла для"), Self::display_of(&program));
        let v = Value::Object(fields);
        self.dispatch_change(title, None, None, move |c| c.add_app_net_rule(&program, &v).map(|_| None));
    }

    fn guard_options_dialog(&mut self) {
        let gate = self.effective_gate();
        let parent = self.active_parent_window();
        let conn = &self.conn;
        let adv_ref = self.adv_win.as_ref();
        let mut repaint = || {
            if let Some(aw) = adv_ref {
                let _ = aw.surf.present(conn, aw.win.window, aw.win.gc, aw.win.depth);
            }
        };
        let Some(changes) = crate::ui_dialogs::show_appguard_options_dialog(
            &self.conn,
            self.screen_num,
            parent,
            &mut self.text,
            &mut self.icons,
            &self.live.status,
            gate.as_deref(),
            self.scale,
            &self.pal,
            &mut repaint,
        ) else {
            return;
        };
        // Deny-by-default cuts off every app without an Allow rule: say which ones are online now.
        if changes.get("mode").and_then(|m| m.as_str()) == Some("deny") {
            let mut names: Vec<String> = self.live.conns.values().filter(|c| !c.path.is_empty() && c.verdict != "allow").map(|c| c.display()).collect();
            names.sort();
            names.dedup();
            let list = if names.is_empty() { String::new() } else { format!("\n\n{}", names.iter().take(20).cloned().collect::<Vec<_>>().join(", ")) };
            let body = format!(
                "{}{list}",
                tr_tpl(
                    "Every app without an Allow rule loses the internet. The resolver, network, time and update programs start in a System group you can change. If you do not confirm within 30 seconds, the change is undone.",
                    "Кожна програма без правила «Дозволити» втратить інтернет. Програми пошуку імен, мережі, часу й оновлень одразу отримують групу «Система», яку можна змінити. Якщо не підтвердити за 30 секунд, зміну буде скасовано.",
                )
            );
            if !self.confirm(i18n::tr("NFUA Firewall"), tr_tpl("Turn on deny by default?", "Увімкнути «типово заборонено»?"), &body, tr_tpl("Turn on", "Увімкнути"), true) {
                return;
            }
        }
        if changes.get("enabled").and_then(|m| m.as_bool()) == Some(false) {
            let body = tr_tpl(
                "Every app rule stops working and blocked apps get the internet back. If you do not confirm within 30 seconds, the change is undone.",
                "Усі правила програм перестануть діяти, і заблоковані програми знову отримають інтернет. Якщо не підтвердити за 30 секунд, зміну буде скасовано.",
            );
            if !self.confirm(i18n::tr("NFUA Firewall"), tr_tpl("Turn App Guard off?", "Вимкнути App Guard?"), body, tr_tpl("Turn off", "Вимкнути"), true) {
                return;
            }
        }
        let title = tr_tpl("App Guard options", "Параметри App Guard").to_string();
        self.dispatch_change(title, None, None, move |c| c.set_app_guard_options(&changes).map(|_| None));
    }
}

/// The filter of a pill, for tests.
#[allow(dead_code)]
pub(crate) fn filter_name(f: LiveFilter) -> &'static str {
    match f {
        LiveFilter::All => "all",
        LiveFilter::Allowed => "allowed",
        LiveFilter::Blocked => "blocked",
        LiveFilter::Tcp => "tcp",
        LiveFilter::Udp => "udp",
        LiveFilter::Mine => "mine",
    }
}
