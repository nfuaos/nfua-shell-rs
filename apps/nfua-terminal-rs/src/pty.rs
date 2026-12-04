//! Pure-Rust POSIX PTY pane (`libc::openpty`, `TIOCSWINSZ`, `tcgetpgrp`, OSC 7 CWD, selection,
//! and R26 ghost-text completion).

use std::env;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths;

use crate::suggest::{pty_allows_suggestions, LocalSuggester};
use crate::vt::{cells_text, TerminalGrid};

/// Caret-boundary prompt-line selection `[anchor, active)` on `row` (Easy Mode).
/// Always kept synchronized with `PtyPane::sel_start` / `sel_end` for rendering and copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptSel {
    pub row: usize,
    pub anchor: usize,
    pub active: usize,
}

impl PromptSel {
    pub fn range(self) -> (usize, usize) {
        if self.anchor <= self.active {
            (self.anchor, self.active)
        } else {
            (self.active, self.anchor)
        }
    }
}

pub struct PtyPane {
    pub id: u64,
    pub master_fd: i32,
    pub child_pid: libc::pid_t,
    pub grid: TerminalGrid,
    pub alive: bool,
    pub sel_start: Option<(usize, usize)>,
    pub sel_end: Option<(usize, usize)>,
    pub prompt_sel: Option<PromptSel>,
    pub dismissed_ghost_for: Option<String>,
    /// Current screen rect of this pane (updated by layout).
    pub rect: (i32, i32, i32, i32),
}

impl PtyPane {
    pub fn spawn(
        id: u64,
        cols: usize,
        rows: usize,
        dark: bool,
        max_scrollback: usize,
        cwd: Option<&Path>,
        cmd_args: Option<&[String]>,
    ) -> Result<Self, String> {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        if rc != 0 {
            return Err("openpty failed".into());
        }

        let work_dir = cwd
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .unwrap_or_else(paths::home_dir);

        let prog_and_args: Vec<CString> = if let Some(args) = cmd_args {
            args.iter()
                .filter_map(|s| CString::new(s.as_str()).ok())
                .collect()
        } else {
            let sh = default_shell();
            vec![CString::new(sh).unwrap_or_else(|_| CString::new("/bin/bash").unwrap())]
        };
        if prog_and_args.is_empty() {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            return Err("empty command".into());
        }

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            return Err("fork failed".into());
        }
        if pid == 0 {
            unsafe {
                libc::close(master);
                libc::setsid();
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave, 0);
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }
            }
            let _ = env::set_current_dir(&work_dir);
            // Strip agent/internal markers cleanly
            for (k, _) in env::vars() {
                if k.starts_with("CLAUDE") || k.starts_with("NFUA_TERMINAL_") {
                    env::remove_var(&k);
                }
            }
            env::set_var("TERM", "xterm-256color");
            env::set_var("COLORTERM", "truecolor");
            let mut ptrs: Vec<*const libc::c_char> =
                prog_and_args.iter().map(|s| s.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            unsafe {
                libc::execvp(ptrs[0], ptrs.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave);
            let flags = libc::fcntl(master, libc::F_GETFL);
            libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let mut grid = TerminalGrid::new(cols, rows, dark);
        grid.set_max_scrollback(max_scrollback);

        Ok(Self {
            id,
            master_fd: master,
            child_pid: pid,
            grid,
            alive: true,
            sel_start: None,
            sel_end: None,
            prompt_sel: None,
            dismissed_ghost_for: None,
            rect: (0, 0, 0, 0),
        })
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        if !self.alive || bytes.is_empty() {
            return;
        }
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(
                    self.master_fd,
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                )
            };
            if n > 0 {
                written += n as usize;
            } else {
                break;
            }
        }
    }

    pub fn write_paste(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.grid.bracketed_paste {
            self.write_bytes(b"\x1b[200~");
            self.write_bytes(text.as_bytes());
            self.write_bytes(b"\x1b[201~");
        } else {
            self.write_bytes(text.as_bytes());
        }
    }

    pub fn read_available(&mut self) -> bool {
        if !self.alive {
            return false;
        }
        let mut buf = [0u8; 32768];
        let mut got = false;
        loop {
            let n = unsafe {
                libc::read(
                    self.master_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n > 0 {
                self.grid.feed(&buf[..n as usize]);
                got = true;
            } else if n == 0 {
                self.alive = false;
                break;
            } else {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                    break;
                }
                self.alive = false;
                break;
            }
        }
        if !self.grid.pending_replies.is_empty() {
            let replies = std::mem::take(&mut self.grid.pending_replies);
            for rep in replies {
                self.write_bytes(&rep);
            }
        }
        got
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(10);
        let rows = rows.max(4);
        if cols == self.grid.cols && rows == self.grid.rows {
            return;
        }
        self.grid.resize(cols, rows);
        let ws = libc::winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ as _, &ws);
        }
    }

    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.grid.bell_rung)
    }

    /// Return the name of a running foreground child process, if any.
    /// Checks both PTY `tcgetpgrp` and `/proc/<shell>/task/<shell>/children`.
    pub fn foreground_process_name(&self) -> Option<String> {
        if !self.alive || self.child_pid <= 0 {
            return None;
        }
        let fg = unsafe { libc::tcgetpgrp(self.master_fd) };
        if fg > 0 && fg != self.child_pid {
            let comm = fs::read_to_string(format!("/proc/{fg}/comm"))
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("pid {fg}"));
            return Some(comm);
        }
        if let Ok(children) = fs::read_to_string(format!(
            "/proc/{}/task/{}/children",
            self.child_pid, self.child_pid
        )) {
            for tok in children.split_whitespace() {
                if let Ok(cpid) = tok.parse::<i32>() {
                    if cpid > 0 && cpid != self.child_pid {
                        let comm = fs::read_to_string(format!("/proc/{cpid}/comm"))
                            .map(|s| s.trim().to_string())
                            .ok()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("pid {cpid}"));
                        return Some(comm);
                    }
                }
            }
        }
        None
    }

    /// True if a process other than the direct shell owns the PTY foreground process group.
    pub fn has_foreground_child(&self) -> bool {
        self.foreground_process_name().is_some()
    }

    /// Extract currently typed command at cursor if at an idle shell prompt.
    pub fn current_typed_command(&self) -> Option<String> {
        if !self.alive
            || self.grid.alt_screen
            || self.grid.scroll_offset != 0
            || !self.grid.cursor_at_eol()
            || self.has_foreground_child()
            || !crate::suggest::pty_allows_suggestions(self.master_fd)
        {
            return None;
        }
        let prefix = self.grid.current_line_prefix();
        crate::suggest::LocalSuggester::extract_typed_command(
            &prefix,
            self.grid.osc133_at_prompt,
            self.grid.osc133_prompt_col,
        )
        .map(ToOwned::to_owned)
    }

    pub fn current_dir(&self) -> PathBuf {
        if let Some(ref uri) = self.grid.cwd_uri {
            if let Some(path) = file_uri_to_path(uri) {
                if path.is_dir() {
                    return path;
                }
            }
        }
        if self.child_pid > 0 {
            if let Ok(p) = fs::read_link(format!("/proc/{}/cwd", self.child_pid)) {
                if p.is_dir() {
                    return p;
                }
            }
        }
        paths::home_dir()
    }

    pub fn title_text(&self) -> String {
        let t = self.grid.title.trim();
        if !t.is_empty() {
            return t.to_string();
        }
        let cwd = self.current_dir();
        let home = paths::home_dir();
        if cwd == home {
            return "~".into();
        }
        cwd.file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| cwd.display().to_string())
    }

    pub fn clear_selection(&mut self) -> bool {
        if self.sel_start.is_some() || self.sel_end.is_some() || self.prompt_sel.is_some() {
            self.sel_start = None;
            self.sel_end = None;
            self.prompt_sel = None;
            true
        } else {
            false
        }
    }

    pub fn select_all(&mut self) {
        self.prompt_sel = None;
        if self.grid.rows > 0 && self.grid.cols > 0 {
            self.sel_start = Some((0, 0));
            self.sel_end = Some((self.grid.rows - 1, self.grid.cols - 1));
        }
    }

    /// True if Easy Mode prompt-line editing is safe right now (at an interactive shell prompt,
    /// not in `alt_screen`, not scrolled back, no foreground child, not a password prompt).
    /// Returns `(cur_row, prompt_start_col, line_end_excl)`.
    pub fn prompt_edit_info(&self) -> Option<(usize, usize, usize)> {
        if self.grid.alt_screen
            || self.grid.scroll_offset != 0
            || self.has_foreground_child()
            || !pty_allows_suggestions(self.master_fd)
        {
            return None;
        }
        let cur_row = self.grid.cur_row;
        let cur_col = self.grid.cur_col;
        let content_len = self.grid.active_row_content_len(cur_row);
        let raw_len = content_len.max(cur_col).min(self.grid.cols);
        let row_chars = self.grid.active_row_chars(cur_row);
        let raw_str: String = row_chars[..raw_len].iter().collect();
        let pstart = LocalSuggester::prompt_start_col(
            &raw_str,
            self.grid.osc133_at_prompt && self.grid.osc133_prompt_row == Some(cur_row),
            self.grid.osc133_prompt_col,
        )?;
        let line_end = content_len.max(cur_col).max(pstart).min(self.grid.cols);
        if cur_col < pstart {
            return None;
        }
        Some((cur_row, pstart, line_end))
    }

    /// Set (or clear when `anchor == active`) a caret-boundary prompt selection on `row`.
    pub fn set_prompt_selection(&mut self, row: usize, anchor: usize, active: usize) {
        if anchor == active {
            self.clear_selection();
            return;
        }
        let ps = PromptSel {
            row,
            anchor,
            active,
        };
        let (s, e) = ps.range();
        self.prompt_sel = Some(ps);
        self.sel_start = Some((row, s));
        self.sel_end = Some((row, e.saturating_sub(1)));
    }

    /// If the current selection is a non-empty span inside the active prompt command
    /// (whether created via keyboard `PromptSel` or mouse drag/double-click on the prompt line),
    /// returns `Some((row, pstart, sel_start, sel_end_excl))`.
    pub fn active_prompt_span(&self) -> Option<(usize, usize, usize, usize)> {
        let (cur_row, pstart, line_end) = self.prompt_edit_info()?;
        if let Some(ps) = self.prompt_sel {
            if ps.row == cur_row {
                let (s, e) = ps.range();
                let s = s.max(pstart).min(line_end);
                let e = e.max(pstart).min(line_end);
                if s < e {
                    return Some((cur_row, pstart, s, e));
                }
            }
        }
        let ((sr, sc), (er, ec)) = self.normalized_selection()?;
        if sr == cur_row && er == cur_row && sc >= pstart && sc < line_end {
            let e = (ec + 1).min(line_end);
            if sc < e {
                return Some((cur_row, pstart, sc, e));
            }
        }
        None
    }

    /// Build the exact minimal PTY byte sequence to move the shell cursor from `cur_col`
    /// to `sel_end` and delete `[sel_start..sel_end)` with Backspaces (`0x7f`).
    pub fn build_delete_span_bytes(cur_col: usize, sel_start: usize, sel_end: usize) -> Vec<u8> {
        let count = sel_end.saturating_sub(sel_start);
        if count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count + 32);
        if sel_end > cur_col {
            for _ in 0..(sel_end - cur_col).min(512) {
                out.extend_from_slice(b"\x1b[C");
            }
        } else if sel_end < cur_col {
            for _ in 0..(cur_col - sel_end).min(512) {
                out.extend_from_slice(b"\x1b[D");
            }
        }
        out.resize(out.len() + count.min(512), 0x7f);
        out
    }

    /// If an Easy Mode prompt-line selection is active, delete that exact span from the shell
    /// line buffer, optionally append `suffix` atomically, clear the selection, and return `true`.
    pub fn delete_prompt_selection_with_suffix(&mut self, suffix: &[u8]) -> bool {
        let Some((_, _, sel_start, sel_end)) = self.active_prompt_span() else {
            return false;
        };
        let cur_col = self.grid.cur_col;
        let mut bytes = Self::build_delete_span_bytes(cur_col, sel_start, sel_end);
        bytes.extend_from_slice(suffix);
        self.clear_selection();
        self.write_bytes(&bytes);
        true
    }

    /// Word-left caret boundary on the active prompt row (for `Ctrl+Shift+Left`).
    pub fn word_step_left(&self, pstart: usize, col: usize) -> usize {
        let chars = self.grid.active_row_chars(self.grid.cur_row);
        let mut c = col.min(chars.len());
        while c > pstart && chars[c - 1].is_whitespace() {
            c -= 1;
        }
        while c > pstart && !chars[c - 1].is_whitespace() {
            c -= 1;
        }
        c.max(pstart)
    }

    /// Word-right caret boundary on the active prompt row (for `Ctrl+Shift+Right`).
    pub fn word_step_right(&self, line_end: usize, col: usize) -> usize {
        let chars = self.grid.active_row_chars(self.grid.cur_row);
        let lim = line_end.min(chars.len());
        let mut c = col.min(lim);
        while c < lim && chars[c].is_whitespace() {
            c += 1;
        }
        while c < lim && !chars[c].is_whitespace() {
            c += 1;
        }
        c
    }

    pub fn normalized_selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let (Some(a), Some(b)) = (self.sel_start, self.sel_end) else {
            return None;
        };
        if a <= b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn selected_text(&self) -> String {
        let Some(((sr, sc), (er, ec))) = self.normalized_selection() else {
            return String::new();
        };
        let mut out = String::new();
        for r in sr..=er.min(self.grid.rows.saturating_sub(1)) {
            let row = self.grid.visible_row(r);
            let start = if r == sr { sc } else { 0 };
            let end = if r == er {
                (ec + 1).min(row.len())
            } else {
                row.len()
            };
            let line = cells_text(&row[start.min(row.len())..end]);
            out.push_str(line.trim_end());
            if r < er {
                out.push('\n');
            }
        }
        out
    }

    /// Compute R26 inline ghost-text suffix if all safety gates pass.
    pub fn compute_ghost(
        &self,
        suggester: &LocalSuggester,
        suggestions_enabled: bool,
        allow_without_pty_check: bool,
    ) -> Option<String> {
        if !suggestions_enabled
            || self.grid.alt_screen
            || self.grid.scroll_offset != 0
            || !self.grid.cursor_at_eol()
        {
            return None;
        }
        if !allow_without_pty_check {
            if self.has_foreground_child() || !pty_allows_suggestions(self.master_fd) {
                return None;
            }
        }
        let prefix = self.grid.current_line_prefix();
        let typed = LocalSuggester::extract_typed_command(
            &prefix,
            self.grid.osc133_at_prompt,
            self.grid.osc133_prompt_col,
        )?;
        if self
            .dismissed_ghost_for
            .as_deref()
            .is_some_and(|d| d == typed)
        {
            return None;
        }
        suggester.ghost_suffix(typed)
    }
}

impl Drop for PtyPane {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.master_fd);
            if self.child_pid > 0 {
                libc::kill(self.child_pid, libc::SIGHUP);
                let mut st: libc::c_int = 0;
                // The shell usually needs a moment to exit after SIGHUP: if it is
                // not gone yet, reap it later instead of leaving a zombie behind.
                if libc::waitpid(self.child_pid, &mut st, libc::WNOHANG) == 0 {
                    if let Ok(mut q) = PENDING_REAP.lock() {
                        q.push((self.child_pid, std::time::Instant::now()));
                    }
                }
            }
        }
    }
}

/// Shells of closed panes that had not exited yet when the pane was dropped
/// (pid + when the pane was closed).
static PENDING_REAP: std::sync::Mutex<Vec<(libc::pid_t, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// A closed pane's shell that ignores SIGHUP this long gets SIGKILL (own child, exact pid),
/// so a stubborn shell can never keep the event loop waking up to reap it.
const REAP_KILL_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

/// Reap closed panes' shells that have exited since (call from the event loop; it
/// retries while the result is non-zero). Returns how many are still pending.
pub fn reap_closed_shells() -> usize {
    let Ok(mut q) = PENDING_REAP.lock() else {
        return 0;
    };
    q.retain(|&(pid, closed_at)| {
        let mut st: libc::c_int = 0;
        let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
        // 0 = still running; -1 (ECHILD) = already reaped elsewhere.
        if r == 0 && closed_at.elapsed() >= REAP_KILL_AFTER {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        r == 0
    });
    q.len()
}

fn default_shell() -> String {
    if let Ok(sh) = env::var("SHELL") {
        if Path::new(&sh).is_file() {
            return sh;
        }
    }
    for cand in ["/bin/bash", "/bin/sh"] {
        if Path::new(cand).is_file() {
            return cand.into();
        }
    }
    "/bin/sh".into()
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let encoded = &rest[slash..];
    let mut bytes = Vec::with_capacity(encoded.len());
    let raw = encoded.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(v) = u8::from_str_radix(
                std::str::from_utf8(&raw[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                bytes.push(v);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prompt_sel_and_delete_span_bytes() {
        let ps = PromptSel {
            row: 0,
            anchor: 20,
            active: 15,
        };
        assert_eq!(ps.range(), (15, 20));
        // Cursor already at sel_end (20): just 5 backspaces
        assert_eq!(
            PtyPane::build_delete_span_bytes(20, 15, 20),
            vec![0x7f; 5]
        );
        // Cursor at sel_start (15): 5 right arrows + 5 backspaces
        let mut expected = b"\x1b[C".repeat(5);
        expected.extend_from_slice(&[0x7f; 5]);
        assert_eq!(PtyPane::build_delete_span_bytes(15, 15, 20), expected);
        // Cursor past sel_end (26): 6 left arrows + 5 backspaces
        let mut expected2 = b"\x1b[D".repeat(6);
        expected2.extend_from_slice(&[0x7f; 5]);
        assert_eq!(PtyPane::build_delete_span_bytes(26, 15, 20), expected2);
    }

    #[test]
    fn test_closed_pane_shell_is_reaped_not_left_as_zombie() {
        let args = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            // Ignore SIGHUP for a moment so the shell is still running at drop time.
            "trap '' HUP; sleep 0.3".to_string(),
        ];
        let pane = PtyPane::spawn(1, 40, 10, true, 1000, None, Some(&args)).expect("spawn pane");
        let pid = pane.child_pid;
        std::thread::sleep(std::time::Duration::from_millis(80));
        drop(pane);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            reap_closed_shells();
            let pending = PENDING_REAP.lock().unwrap().iter().any(|&(p, _)| p == pid);
            if !pending {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "shell {pid} never reaped");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // No zombie entry is left in the process table.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(!stat.contains(") Z "), "zombie left behind: {stat}");
    }

    /// A closed pane's shell that ignores SIGHUP forever is SIGKILLed after
    /// `REAP_KILL_AFTER`, so it neither lingers nor keeps the loop waking up.
    #[test]
    fn test_closed_shell_ignoring_hup_is_killed_and_reaped() {
        let args = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "trap '' HUP; exec sleep 30".to_string(),
        ];
        let pane = PtyPane::spawn(3, 40, 10, true, 1000, None, Some(&args)).expect("spawn pane");
        let pid = pane.child_pid;
        std::thread::sleep(std::time::Duration::from_millis(80));
        drop(pane);
        let deadline = std::time::Instant::now() + REAP_KILL_AFTER + std::time::Duration::from_secs(5);
        loop {
            reap_closed_shells();
            let pending = PENDING_REAP.lock().unwrap().iter().any(|&(p, _)| p == pid);
            if !pending {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "stubborn shell {pid} never killed");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists(), "pid {pid} still exists");
    }

    #[test]
    fn test_selected_text_skips_wide_spacers() {
        let args = vec!["/bin/sh".to_string(), "-c".to_string(), "sleep 2".to_string()];
        let mut pane = PtyPane::spawn(2, 20, 4, true, 1000, None, Some(&args)).expect("spawn pane");
        pane.grid.feed("a日本b".as_bytes());
        pane.sel_start = Some((0, 0));
        pane.sel_end = Some((0, 5));
        assert_eq!(pane.selected_text(), "a日本b");
    }
}
