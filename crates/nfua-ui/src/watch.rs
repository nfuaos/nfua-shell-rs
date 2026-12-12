//! Live reload of the effective per-app `UiStyle` (Classic ↔ Modern) and theme.
//!
//! One `stat()` per [`StyleWatch::poll`]; `theme.json` is only re-read when its signature
//! changes, so it is cheap enough to call on every event-loop tick.

use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::theme::{self, UiStyle};
use std::path::PathBuf;

/// Result of one [`StyleWatch::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEvent {
    /// `theme.json` did not change.
    Unchanged,
    /// `theme.json` changed (mode, accent, palette …) but the UI style stayed the same.
    ThemeChanged,
    /// The effective UI style flipped (Classic ↔ Modern).
    StyleChanged(UiStyle),
}

impl WatchEvent {
    /// True when the window needs a repaint.
    pub fn needs_repaint(self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

/// Tracks `theme.json` and the effective `UiStyle` for one app name.
#[derive(Debug, Clone)]
pub struct StyleWatch {
    app: String,
    path: PathBuf,
    sig: Option<FileSig>,
    style: UiStyle,
}

impl StyleWatch {
    /// Start watching for `app` (the `app_ui_styles` key, e.g. `"taskmgr"`).
    pub fn new(app: &str) -> Self {
        let path = theme::theme_file();
        let sig = config::signature(&path);
        Self {
            app: app.to_string(),
            path,
            sig,
            style: theme::effective_ui_style(app),
        }
    }

    /// Build with a fixed style (tests, `--style` overrides); polling still works.
    pub fn with_style(app: &str, style: UiStyle) -> Self {
        let mut w = Self::new(app);
        w.style = style;
        w
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    /// The style in effect after the last poll.
    pub fn style(&self) -> UiStyle {
        self.style
    }

    pub fn is_modern(&self) -> bool {
        self.style.is_modern()
    }

    /// Check `theme.json` once.
    pub fn poll(&mut self) -> WatchEvent {
        let sig = config::signature(&self.path);
        if sig == self.sig {
            return WatchEvent::Unchanged;
        }
        self.sig = sig;
        self.refresh()
    }

    /// Re-read the effective style unconditionally (e.g. after an IPC "reload").
    pub fn refresh(&mut self) -> WatchEvent {
        let now = theme::effective_ui_style(&self.app);
        if now != self.style {
            self.style = now;
            WatchEvent::StyleChanged(now)
        } else {
            WatchEvent::ThemeChanged
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    // Tests in this module share process-wide env vars.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn tmp_theme(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nfua-ui-watch-{}-{tag}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        dir.join("theme.json")
    }

    #[test]
    fn detects_classic_modern_flip_and_per_app_override() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = tmp_theme("flip");
        fs::write(&path, r#"{"ui_style":"classic"}"#).unwrap();
        std::env::set_var("NFUA_SHELL_THEME_FILE", &path);
        std::env::remove_var("NFUA_SHELL_UI_STYLE");

        let mut w = StyleWatch::new("taskmgr");
        assert_eq!(w.style(), UiStyle::Classic);
        assert_eq!(w.poll(), WatchEvent::Unchanged);

        fs::write(&path, r##"{"ui_style":"modern","accent":"#ff0000"}"##).unwrap();
        assert_eq!(w.poll(), WatchEvent::StyleChanged(UiStyle::Modern));
        assert!(w.is_modern());

        fs::write(&path, r##"{"ui_style":"modern","accent":"#00ff00","apps":"light"}"##).unwrap();
        assert_eq!(w.poll(), WatchEvent::ThemeChanged);

        fs::write(&path, r#"{"ui_style":"modern","app_ui_styles":{"taskmgr":"classic"}}"#).unwrap();
        assert_eq!(w.poll(), WatchEvent::StyleChanged(UiStyle::Classic));
        assert!(w.poll() == WatchEvent::Unchanged);

        std::env::remove_var("NFUA_SHELL_THEME_FILE");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn events_report_repaint() {
        assert!(!WatchEvent::Unchanged.needs_repaint());
        assert!(WatchEvent::ThemeChanged.needs_repaint());
        assert!(WatchEvent::StyleChanged(UiStyle::Modern).needs_repaint());
    }
}
