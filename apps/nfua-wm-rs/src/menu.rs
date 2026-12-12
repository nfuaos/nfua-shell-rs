//! Window menu (title bar right click, Alt+Space).
//!
//! The shared menu runs its own modal event loop. It therefore gets its own thread and X connection:
//! the window manager keeps answering clients while the menu is open and loses none of its events.

use nfua_common_rs::context_menu::{show_context_menu, MenuItem, MenuMark};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::text::TextEngine;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use x11rb::protocol::xproto::Window;

/// A forgotten menu gives its grabs back after this long.
const MAX_OPEN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Restore,
    Minimize,
    Maximize,
    Above,
    Close,
}

impl Choice {
    const ALL: [Self; 5] = [Self::Restore, Self::Minimize, Self::Maximize, Self::Above, Self::Close];

    fn id(self) -> &'static str {
        match self {
            Self::Restore => "restore",
            Self::Minimize => "minimize",
            Self::Maximize => "maximize",
            Self::Above => "above",
            Self::Close => "close",
        }
    }
}

/// What the window can do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Can {
    pub restore: bool,
    pub minimize: bool,
    pub maximize: bool,
    /// Already always on top.
    pub above: bool,
}

pub fn items(can: Can) -> Vec<MenuItem> {
    let item = |c: Choice, label: &str, on: bool| MenuItem::action(c.id(), label).with_enabled(on);
    let mark = if can.above { MenuMark::Check } else { MenuMark::None };
    vec![
        item(Choice::Restore, i18n::tr("Restore"), can.restore),
        item(Choice::Minimize, i18n::tr("Minimize"), can.minimize),
        item(Choice::Maximize, i18n::tr("Maximize"), can.maximize),
        MenuItem::Separator,
        item(Choice::Above, i18n::tr("Always on Top"), true).with_mark(mark),
        MenuItem::Separator,
        item(Choice::Close, i18n::tr("Close"), true).with_shortcut("Alt+F4"),
    ]
}

/// An open menu; its descriptor becomes readable when the menu is done.
#[derive(Debug)]
pub struct Open {
    pub win: Window,
    done: UnixStream,
}

impl Open {
    pub fn start(win: Window, can: Can, at: (i32, i32), scale: f32) -> Option<Self> {
        let (done, mut tell) = UnixStream::pair().ok()?;
        let body = move || {
            let pick = || {
                i18n::reload_active_locale();
                let (conn, screen) = x11rb::connect(None).ok()?;
                let mut text = TextEngine::new(None)?;
                let mut icons = IconLoader::new();
                show_context_menu(
                    &conn, screen, &mut text, &mut icons, &items(can), at.0, at.1, scale, Some(MAX_OPEN),
                )
            };
            // Closing the socket afterwards is the signal, an empty answer means dismissed.
            let _ = tell.write_all(pick().unwrap_or_default().as_bytes());
        };
        std::thread::Builder::new().name("nfua-wm-menu".into()).spawn(body).ok()?;
        Some(Self { win, done })
    }

    pub fn fd(&self) -> RawFd {
        self.done.as_raw_fd()
    }

    /// Read the answer once [`Self::fd`] is readable.
    pub fn finish(mut self) -> Option<(Window, Choice)> {
        let mut id = String::new();
        self.done.read_to_string(&mut id).ok()?;
        Choice::ALL.into_iter().find(|c| c.id() == id).map(|c| (self.win, c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_follow_the_window() {
        let can = Can { restore: false, minimize: true, maximize: true, above: true };
        let menu = items(can);
        let enabled: Vec<(String, bool)> = menu
            .iter()
            .filter_map(|i| match i {
                MenuItem::Action { label, enabled, .. } => Some((label.clone(), *enabled)),
                _ => None,
            })
            .collect();
        let want = [
            (i18n::tr("Restore"), false),
            (i18n::tr("Minimize"), true),
            (i18n::tr("Maximize"), true),
            (i18n::tr("Always on Top"), true),
            (i18n::tr("Close"), true),
        ];
        assert_eq!(enabled, want.map(|(l, e)| (l.to_string(), e)));
        assert!(menu.iter().any(|i| matches!(i, MenuItem::Action { mark: MenuMark::Check, .. })));
    }
}
