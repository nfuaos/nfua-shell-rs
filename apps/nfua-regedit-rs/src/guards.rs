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
    // ---- red: critical (typed confirmation) & danger (Yes / No)
    Rule {
        pattern: "xfconf:xfwm4/general/use_compositing",
        level: GuardLevel::Critical,
        reason: "The window manager's compositor is off by default in this shell: turned on here it starts at once and at every log-in (frame pacing and input lag in games and video players change).",
        tool: "Settings > System > Display (the compositor switch).",
    },
    Rule {
        pattern: "xfconf:xfwm4/general/vblank_mode",
        level: GuardLevel::Danger,
        reason: "The compositor's vsync method belongs to the compositor, which is off by default.",
        tool: "Settings > System > Display (the compositor switch).",
    },
    Rule {
        pattern: "xfconf:displays/*",
        level: GuardLevel::Critical,
        reason: "Monitor modes, refresh rates and placement: the settings daemon applies a changed profile at once, and a mode the screen cannot show leaves it black.",
        tool: "Settings > System > Display (nfua-settings display), which keeps the old mode if you do not confirm.",
    },
    Rule {
        pattern: "xfconf:xsettings/Gdk/WindowScalingFactor",
        level: GuardLevel::Critical,
        reason: "The screen scale is set in more than one place that must agree (this key and the Qt scale of the session); the shell's apps and the window frames are drawn for it.",
        tool: "Settings > System > Display (scale is shown there; a scaling page is planned).",
    },
    Rule {
        pattern: "xfconf:xsettings/Xft/DPI",
        level: GuardLevel::Critical,
        reason: "The font DPI belongs to the screen scale: changing it alone makes GTK text a different size from everything else.",
        tool: "Settings > System > Display.",
    },
    Rule {
        pattern: "xfconf:xfce4-session/sessions/Failsafe*",
        level: GuardLevel::Critical,
        reason: "The session's failsafe list starts the window manager and the settings daemon at every log-in (the saved session is off): a wrong entry here means no window frames or no settings daemon after the next log-in.",
        tool: "Startup apps (nfua-startup) for programs started at log-in.",
    },
    Rule {
        pattern: "xfconf:xfce4-power-manager/xfce4-power-manager/power-button-action",
        level: GuardLevel::Danger,
        reason: "What xfce4-power-manager does with the power button (3 = ask). Power Options (nfua-power) handles the button now; if xfce4-power-manager takes over again (nfua-power's undo), a wrong value here powers the computer off at a touch.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "xfconf:xfce4-power-manager/xfce4-power-manager/dpms-*",
        level: GuardLevel::Danger,
        reason: "Sleep and screen blanking belong to Power Options.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "xfconf:xfce4-power-manager/xfce4-power-manager/blank-*",
        level: GuardLevel::Danger,
        reason: "Screen blanking belongs to Power Options.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "xfconf:xfce4-power-manager/xfce4-power-manager/presentation-mode",
        level: GuardLevel::Danger,
        reason: "Presentation mode keeps the screen from blanking.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "xfconf:xfce4-power-manager/xfce4-power-manager/inactivity-*",
        level: GuardLevel::Danger,
        reason: "Sleep after inactivity belongs to Power Options.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "xfconf:keyboard-layout/Default/XkbOptions/*",
        level: GuardLevel::Danger,
        reason: "The XKB options decide how the keyboard layout is switched and what extra keys do; an XKB group option (grp:ctrl_shift_toggle) breaks Ctrl+Shift shortcuts.",
        tool: "Settings > Time & Language > Keyboard.",
    },
    Rule {
        pattern: "dconf:org/gnome/desktop/interface/scaling-factor",
        level: GuardLevel::Critical,
        reason: "GTK 4 / libadwaita apps take the screen scale from here; it must agree with xsettings.",
        tool: "Settings > System > Display.",
    },
    Rule {
        pattern: "dconf:org/gnome/desktop/interface/text-scaling-factor",
        level: GuardLevel::Critical,
        reason: "Text scale of GTK 4 apps, part of the screen scale.",
        tool: "Settings > System > Display.",
    },
    // ---- danger: keyboard shortcuts
    Rule {
        pattern: "xfconf:xfce4-keyboard-shortcuts/*",
        level: GuardLevel::Danger,
        reason: "Keyboard shortcuts are kept by the shell's keyboard shortcut tool (nfua-keybinder), which writes this channel; a change made only here can be lost or undone when it writes it again (and some keys, like <Super>Tab, are left out on purpose).",
        tool: "Settings > Keyboard shortcuts (nfua-keybinder).",
    },
    // ---- warned (yellow)
    Rule {
        pattern: "xfconf:xfce4-session/*",
        level: GuardLevel::Warn,
        reason: "Session settings decide what starts and how log-out works.",
        tool: "Startup apps (nfua-startup) for login items.",
    },
    Rule {
        pattern: "xfconf:xfce4-power-manager/*",
        level: GuardLevel::Warn,
        reason: "Power Options (nfua-power) replaced xfce4-power-manager; these keys take effect again only if that is undone.",
        tool: "Power Options (nfua-power).",
    },
    Rule {
        pattern: "xfconf:xfce4-screensaver/*",
        level: GuardLevel::Warn,
        reason: "The lock screen (nfua-lockscreen) replaced the screen saver; these keys take effect again only if that is undone.",
        tool: "the lock screen's own setup (nfua-lockscreen).",
    },
    Rule {
        pattern: "xfconf:xfwm4/general/theme",
        level: GuardLevel::Warn,
        reason: "The window frames are the shell's own theme (nfua-frames).",
        tool: "Settings > Personalization > Window frames (nfua-frames).",
    },
    Rule {
        pattern: "xfconf:xfwm4/general/wrap_windows",
        level: GuardLevel::Warn,
        reason: "Must stay false: with it on, xfwm4's own move-snapping (halves, quarters) never runs.",
        tool: "Settings > System > Multitasking.",
    },
    Rule {
        pattern: "xfconf:xfwm4/general/tile_on_move",
        level: GuardLevel::Warn,
        reason: "xfwm4's move-snapping, part of the shell's snapping with edge-grab.",
        tool: "Settings > System > Multitasking.",
    },
    Rule {
        pattern: "xfconf:xfwm4/general/sync_to_vblank",
        level: GuardLevel::Warn,
        reason: "Compositor setting; the compositor is off by default.",
        tool: "Settings > System > Display (the compositor switch).",
    },
    Rule {
        pattern: "xfconf:xfwm4/general/unredirect_overlays",
        level: GuardLevel::Warn,
        reason: "Compositor setting; the compositor is off by default.",
        tool: "Settings > System > Display (the compositor switch).",
    },
    Rule {
        pattern: "xfconf:xsettings/Xft/*",
        level: GuardLevel::Warn,
        reason: "Font smoothing: the shell-wide switch keeps fontconfig, X resources and xsettings in step.",
        tool: "nfua-fonts --smoothing on|off (Settings > Fonts).",
    },
    Rule {
        pattern: "xfconf:xsettings/Net/ThemeName",
        level: GuardLevel::Warn,
        reason: "The GTK theme of the shell's look.",
        tool: "Settings > Personalization.",
    },
    Rule {
        pattern: "xfconf:xsettings/Net/IconThemeName",
        level: GuardLevel::Warn,
        reason: "The icon theme of the shell's look.",
        tool: "Settings > Personalization.",
    },
    Rule {
        pattern: "xfconf:xsettings/Gtk/FontName",
        level: GuardLevel::Warn,
        reason: "The UI font is chosen by the shell's font roles.",
        tool: "Settings > Fonts.",
    },
    Rule {
        pattern: "xfconf:keyboard-layout/*",
        level: GuardLevel::Warn,
        reason: "The keyboard layouts and how they are switched.",
        tool: "Settings > Time & Language > Keyboard.",
    },
    Rule {
        pattern: "xfconf:pointers/*",
        level: GuardLevel::Warn,
        reason: "Mouse speed and acceleration of each pointer device.",
        tool: "Settings > Devices > Mouse.",
    },
    Rule {
        pattern: "xfconf:xfce4-desktop/*",
        level: GuardLevel::Warn,
        reason: "The shell's desktop (nfua-desktop) replaces xfdesktop; these keys are xfdesktop's, kept as its fallback.",
        tool: "Settings > Personalization (desktop).",
    },
    Rule {
        pattern: "xfconf:xfce4-panel/*",
        level: GuardLevel::Warn,
        reason: "The shell's taskbar replaces xfce4-panel; these keys are the panel's fallback.",
        tool: "Settings > Personalization > Taskbar.",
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

    #[test]
    fn test_guard_tiers() {
        assert_eq!(
            rule_for("xfconf:xfwm4/general/use_compositing").map(|r| r.level),
            Some(GuardLevel::Critical)
        );
        assert_eq!(
            rule_for("xfconf:displays/Default/HDMI-0/Active").map(|r| r.level),
            Some(GuardLevel::Critical)
        );
        assert_eq!(
            rule_for("xfconf:xsettings/Gdk/WindowScalingFactor").map(|r| r.level),
            Some(GuardLevel::Critical)
        );
        assert_eq!(
            rule_for("xfconf:xfce4-keyboard-shortcuts/commands/custom/<Super>r").map(|r| r.level),
            Some(GuardLevel::Danger)
        );
        assert_eq!(
            rule_for("xfconf:xfwm4/general/theme").map(|r| r.level),
            Some(GuardLevel::Warn)
        );
        assert_eq!(
            rule_for("dconf:org/gnome/desktop/interface/scaling-factor").map(|r| r.level),
            Some(GuardLevel::Critical)
        );
        assert_eq!(rule_for("xfconf:regedit-test/types/an_int"), None);
    }

    #[test]
    fn test_guard_key_subtree() {
        assert_eq!(
            rule_for_key("xfconf:displays", &[]).map(|r| r.level),
            Some(GuardLevel::Critical)
        );
        assert_eq!(
            rule_for_key("xfconf:xfce4-session", &[]).map(|r| r.level),
            Some(GuardLevel::Critical)
        );
        assert_eq!(
            rule_for_key("xfconf:xsettings", &[]).map(|r| r.level),
            Some(GuardLevel::Critical)
        );
    }

    #[test]
    fn test_all_rules_generic_no_pc_specifics() {
        assert!(RULES.len() >= 30);
        for r in RULES {
            let combined = format!("{} {}", r.reason, r.tool).to_ascii_lowercase();
            for forbidden in [
                "160 hz",
                "hdmi",
                "200 %",
                "xsessionrc",
                "apply-hotkeys",
                "ctrl-shift-layout",
                "nvidia",
                "ukrainian",
                "notes/",
            ] {
                assert!(
                    !combined.contains(forbidden),
                    "rule {} contains forbidden term {}",
                    r.pattern,
                    forbidden
                );
            }
        }
    }
}
