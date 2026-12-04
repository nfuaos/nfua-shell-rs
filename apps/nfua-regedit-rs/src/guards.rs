//! Guarded keys: settings the shell keeps on purpose or that another tool owns.
//!
//! 1:1 parity with `guards.py` (3-tier warnings, no hard locks on HKCU):
//! - `Critical`: red warning + reason + right tool + "Export key first..." + typed confirmation
//! - `Danger`:   red warning + reason + "Export key first..." + Yes / No (No is default)
//! - `Warn`:     yellow "Are you sure?" + reason; No is default

/// Guard severity tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GuardLevel {
    Warn = 1,
    Danger = 2,
    Critical = 3,
    Refuse = 4,
}

impl GuardLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::Critical => "critical",
            Self::Danger => "danger",
            Self::Warn => "warn",
        }
    }

    pub fn is_red(self) -> bool {
        matches!(self, Self::Critical | Self::Danger)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub pattern: &'static str,
    pub level: GuardLevel,
    pub reason: &'static str,
    pub tool: &'static str,
}

impl Rule {
    pub fn text(&self) -> String {
        if self.tool.is_empty() {
            self.reason.to_string()
        } else {
            format!("{}\n\nUse instead: {}", self.reason, self.tool)
        }
    }

    pub fn is_red(&self) -> bool {
        self.level.is_red()
    }
}

pub const RULES: &[Rule] = &[
    // ---- red: critical (typed confirmation): session / display / window manager breakers
    Rule {
        pattern: "nfua:wm/*composit*",
        level: GuardLevel::Critical,
        reason: "The window manager's compositor is off by default in this shell: turned on here it starts at once and at every log-in (frame pacing and input lag in games and video players change).",
        tool: "Settings > System > Display (the compositor switch).",
    },
    Rule {
        pattern: "nfua:wm/config/*",
        level: GuardLevel::Critical,
        reason: "The window manager reads this file at every start: a value it cannot use leaves windows without frames, focus or snapping until it is fixed.",
        tool: "Settings > Personalization and Settings > System > Multitasking.",
    },
    Rule {
        pattern: "nfua:session/config/window_manager",
        level: GuardLevel::Critical,
        reason: "The session starts this window manager at every log-in: a wrong name means no window frames after the next log-in.",
        tool: "Settings > System (session).",
    },
    Rule {
        pattern: "nfua:session/config/services*",
        level: GuardLevel::Critical,
        reason: "The session starts these services at every log-in (taskbar, desktop, notifications): a wrong list leaves the desktop half started after the next log-in.",
        tool: "Startup apps (nfua-startup) for programs started at log-in.",
    },
    Rule {
        pattern: "nfua:settings/display-mode/*",
        level: GuardLevel::Critical,
        reason: "Monitor modes, refresh rates and placement: a mode the screen cannot show leaves it black.",
        tool: "Settings > System > Display (nfua-settings display), which keeps the old mode if you do not confirm.",
    },
    Rule {
        pattern: "nfua:*/*scale_factor*",
        level: GuardLevel::Critical,
        reason: "The screen scale is set in more than one place that must agree; the shell's apps and the window frames are drawn for it.",
        tool: "Settings > System > Display.",
    },
    Rule {
        pattern: "nfua:*/global_scale",
        level: GuardLevel::Critical,
        reason: "The screen scale is set in more than one place that must agree; the shell's apps and the window frames are drawn for it.",
        tool: "Settings > System > Display.",
    },
    Rule {
        pattern: "nfua:*/*[dD][pP][iI]",
        level: GuardLevel::Critical,
        reason: "The font DPI belongs to the screen scale: changing it alone makes text a different size from everything else.",
        tool: "Settings > System > Display.",
    },
    Rule {
        pattern: "dconf:org/gnome/desktop/interface/scaling-factor",
        level: GuardLevel::Critical,
        reason: "GTK 4 / libadwaita apps take the screen scale from here; it must agree with the session's scale.",
        tool: "Settings > System > Display.",
    },
    Rule {
        pattern: "dconf:org/gnome/desktop/interface/text-scaling-factor",
        level: GuardLevel::Critical,
        reason: "Text scale of GTK 4 apps, part of the screen scale.",
        tool: "Settings > System > Display.",
    },
    // ---- red: danger (Yes / No): power, shortcuts, input
    Rule {
        pattern: "nfua:power/*",
        level: GuardLevel::Danger,
        reason: "Power Options decide what the power button does, sleep and screen blanking: a wrong value can power the computer off at a touch or never blank the screen.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "nfua:keybinder/*",
        level: GuardLevel::Danger,
        reason: "Keyboard shortcuts are kept by the shell's keyboard shortcut tool (nfua-keybinder), which writes these files; a change made only here can be lost or undone when it writes them again.",
        tool: "Settings > Keyboard shortcuts (nfua-keybinder).",
    },
    Rule {
        pattern: "nfua:session/hotkeys*",
        level: GuardLevel::Danger,
        reason: "The session's global hotkeys: a wrong entry can take a key away from every app.",
        tool: "Settings > Keyboard shortcuts (nfua-keybinder).",
    },
    Rule {
        pattern: "nfua:*/key_repeat_*",
        level: GuardLevel::Danger,
        reason: "Key repeat delay and rate: extreme values make the keyboard unusable until they are changed back.",
        tool: "Settings > Devices > Keyboard.",
    },
    Rule {
        pattern: "nfua:*/*xkb*",
        level: GuardLevel::Danger,
        reason: "The XKB options decide how the keyboard layout is switched and what extra keys do.",
        tool: "Settings > Time & Language > Keyboard.",
    },
    Rule {
        pattern: "nfua:lockscreen/*",
        level: GuardLevel::Danger,
        reason: "The lock screen guards the session: a wrong value can keep it from locking, or lock at once.",
        tool: "Settings > Accounts > Sign-in options.",
    },
    // ---- warned (yellow)
    Rule {
        pattern: "nfua:wm/*",
        level: GuardLevel::Warn,
        reason: "Window manager data (remembered window spots and the like).",
        tool: "",
    },
    Rule {
        pattern: "nfua:session/*",
        level: GuardLevel::Warn,
        reason: "Session settings decide the look the session starts with (themes, cursor, fonts) and what starts at log-in.",
        tool: "Settings > Personalization.",
    },
    Rule {
        pattern: "nfua:frames/*",
        level: GuardLevel::Warn,
        reason: "The window frames are the shell's own theme (nfua-frames).",
        tool: "Settings > Personalization > Window frames.",
    },
    Rule {
        pattern: "nfua:theme*",
        level: GuardLevel::Warn,
        reason: "The shell-wide theme (dark / light, accent colour) all apps follow.",
        tool: "Settings > Personalization > Colours.",
    },
    Rule {
        pattern: "nfua:font*",
        level: GuardLevel::Warn,
        reason: "The UI fonts are chosen by the shell's font roles and the font smoothing switch.",
        tool: "Settings > Fonts.",
    },
    Rule {
        pattern: "nfua:*/*font*",
        level: GuardLevel::Warn,
        reason: "The UI fonts are chosen by the shell's font roles.",
        tool: "Settings > Fonts.",
    },
    Rule {
        pattern: "nfua:taskbar/*",
        level: GuardLevel::Warn,
        reason: "The taskbar's layout and buttons.",
        tool: "Settings > Personalization > Taskbar.",
    },
    Rule {
        pattern: "nfua:settings/*",
        level: GuardLevel::Warn,
        reason: "Settings app data (display modes, storage, window spots).",
        tool: "Settings.",
    },
    Rule {
        pattern: "dconf:org/gnome/desktop/interface/font-name",
        level: GuardLevel::Warn,
        reason: "The UI font is chosen by the shell's font roles.",
        tool: "Settings > Fonts.",
    },
    Rule {
        pattern: "dconf:org/gnome/desktop/interface/*-font-name",
        level: GuardLevel::Warn,
        reason: "The UI fonts are chosen on purpose.",
        tool: "Settings > Fonts.",
    },
];

/// Case-sensitive shell-style wildcard matching (matching Python `fnmatch.fnmatchcase`).
pub fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fn rec(n: &[char], p: &[char]) -> bool {
        let mut ni = 0;
        let mut pi = 0;
        let mut star_pi: Option<usize> = None;
        let mut star_ni: usize = 0;
        while ni < n.len() {
            if pi < p.len() && p[pi] == '*' {
                star_pi = Some(pi);
                pi += 1;
                star_ni = ni;
            } else if pi < p.len() && p[pi] == '?' {
                pi += 1;
                ni += 1;
            } else if pi < p.len() && p[pi] == '[' {
                if let Some((matched, next_pi)) = match_bracket(n[ni], p, pi) {
                    if matched {
                        pi = next_pi;
                        ni += 1;
                        continue;
                    }
                } else if p[pi] == n[ni] {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                if let Some(sp) = star_pi {
                    pi = sp + 1;
                    star_ni += 1;
                    ni = star_ni;
                } else {
                    return false;
                }
            } else if pi < p.len() && p[pi] == n[ni] {
                pi += 1;
                ni += 1;
            } else if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ni += 1;
                ni = star_ni;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == '*' {
            pi += 1;
        }
        pi == p.len()
    }
    rec(&n, &p)
}

fn match_bracket(ch: char, p: &[char], start: usize) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negate = p[i] == '!' || p[i] == '^';
    if negate {
        i += 1;
    }
    let mut found = false;
    let first = i;
    while i < p.len() {
        if p[i] == ']' && i > first {
            let ok = if negate { !found } else { found };
            return Some((ok, i + 1));
        }
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if ch >= p[i] && ch <= p[i + 2] {
                found = true;
            }
            i += 3;
        } else {
            if ch == p[i] {
                found = true;
            }
            i += 1;
        }
    }
    None
}

/// Return the most severe rule from an iterator (first among equals).
pub fn worst<'a>(rules: impl IntoIterator<Item = Option<&'a Rule>>) -> Option<&'a Rule> {
    let mut best: Option<&'a Rule> = None;
    for r in rules.into_iter().flatten() {
        if best.map(|b| r.level > b.level).unwrap_or(true) {
            best = Some(r);
        }
    }
    best
}

/// The most severe rule matching a single canonical value name.
pub fn rule_for(canonical: &str) -> Option<&'static Rule> {
    worst(
        RULES
            .iter()
            .filter(|r| fnmatchcase(canonical, r.pattern))
            .map(Some),
    )
}

/// The most severe rule matching a key itself, anything inside it, or any of its values.
pub fn rule_for_key(canonical_key: &str, value_names: &[String]) -> Option<&'static Rule> {
    let prefix = format!("{}/", canonical_key.trim_end_matches('/'));
    worst(
        RULES
            .iter()
            .filter(|r| {
                fnmatchcase(canonical_key, r.pattern)
                    || fnmatchcase(&prefix, r.pattern)
                    || r.pattern.starts_with(&prefix)
                    || value_names.iter().any(|v| fnmatchcase(v, r.pattern))
            })
            .map(Some),
    )
}

/// Formatted lines for `nfua-regedit --guards`.
pub fn table() -> Vec<String> {
    RULES
        .iter()
        .map(|r| {
            let tool = if r.tool.is_empty() {
                String::new()
            } else {
                format!("\n         -> {}", r.tool)
            };
            format!("{:<8} {}\n         {}{}", r.level.as_str(), r.pattern, r.reason, tool)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(c: &str) -> Option<GuardLevel> {
        rule_for(c).map(|r| r.level)
    }

    #[test]
    fn test_guard_tiers() {
        assert_eq!(level("nfua:wm/config/selective_composite_auto"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:wm/config/edge_snap"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:session/config/window_manager"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:session/config/services"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:settings/display-mode/rate"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:settings/display-mode/global_scale"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:session/config/xsettings_extra/Xft/DPI"), Some(GuardLevel::Critical));
        assert_eq!(level("dconf:org/gnome/desktop/interface/scaling-factor"), Some(GuardLevel::Critical));
        assert_eq!(level("nfua:power/config/sleep_after"), Some(GuardLevel::Danger));
        assert_eq!(level("nfua:keybinder/look/theme"), Some(GuardLevel::Danger));
        assert_eq!(level("nfua:session/config/key_repeat_rate"), Some(GuardLevel::Danger));
        assert_eq!(level("nfua:lockscreen/config/idle_minutes"), Some(GuardLevel::Danger));
        assert_eq!(level("nfua:session/config/gtk_theme_dark"), Some(GuardLevel::Warn));
        assert_eq!(level("nfua:session/config/font_name"), Some(GuardLevel::Warn));
        assert_eq!(level("nfua:wm/window-memory/x"), Some(GuardLevel::Warn));
        assert_eq!(level("nfua:theme/mode"), Some(GuardLevel::Warn));
        assert_eq!(level("nfua:calc/settings/precision"), None);
        assert_eq!(level("nfua-system:wm/config/x"), None);
    }

    #[test]
    fn test_guard_key_subtree() {
        assert_eq!(rule_for_key("nfua:wm", &[]).map(|r| r.level), Some(GuardLevel::Critical));
        assert_eq!(rule_for_key("nfua:session", &[]).map(|r| r.level), Some(GuardLevel::Critical));
        assert_eq!(rule_for_key("nfua:settings", &[]).map(|r| r.level), Some(GuardLevel::Critical));
        assert_eq!(rule_for_key("nfua:power", &[]).map(|r| r.level), Some(GuardLevel::Danger));
        assert_eq!(rule_for_key("nfua:calc", &[]), None);
    }

    #[test]
    fn test_all_rules_generic_no_pc_specifics_and_no_legacy_desktop() {
        assert!(RULES.len() >= 20);
        for r in RULES {
            assert!(
                r.pattern.starts_with("nfua:") || r.pattern.starts_with("dconf:"),
                "rule {} is not on an NFUA or dconf key",
                r.pattern
            );
            let combined = format!("{} {} {}", r.pattern, r.reason, r.tool).to_ascii_lowercase();
            for forbidden in [
                "160 hz", "hdmi", "200 %", "xsessionrc", "apply-hotkeys", "ctrl-shift-layout",
                "nvidia", "ukrainian", "notes/", "xfce", "xfconf", "xfwm", "xsettings/",
            ] {
                assert!(!combined.contains(forbidden), "rule {} contains {forbidden}", r.pattern);
            }
        }
    }
}
