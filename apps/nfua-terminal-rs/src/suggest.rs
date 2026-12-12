//! R26 Local Command Suggestions & Inline Ghost-Text Autocomplete (strictly local, zero network).
//!
//! Reads `~/.bash_history` (most recent first, filtering secret/password assignments) +
//! `$PATH` executables + shell builtins + current-session commands.
//! Auto-suppressed in alternate-screen TUI apps (`vim`/`htop`), scrolled-up view,
//! password prompts (termios `~ECHO` or raw mode `~ISIG` or line heuristics), and whenever
//! a foreground child process owns the PTY.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::i18n;
use nfua_common_rs::paths;

const SHELL_BUILTINS: &[&str] = &[
    "alias", "bg", "bind", "break", "builtin", "cd", "command", "complete", "continue", "declare",
    "dirs", "disown", "echo", "enable", "eval", "exec", "exit", "export", "false", "fc", "fg",
    "hash", "help", "history", "jobs", "kill", "local", "logout", "popd", "printf", "pushd", "pwd",
    "read", "readonly", "return", "set", "shift", "shopt", "source", "suspend", "test", "time",
    "times", "trap", "true", "type", "typeset", "ulimit", "umask", "unalias", "unset", "wait",
];

const SENSITIVE_MARKERS: &[&str] = &[
    "password=",
    "passwd=",
    "secret=",
    "api_key=",
    "access_token=",
    "auth_token=",
    "private_key=",
];

pub struct LocalSuggester {
    /// Deduplicated command history ordered most-recent first.
    history: Vec<String>,
    /// Sorted unique executable names from `$PATH` + shell builtins.
    path_bins: Vec<String>,
}

impl LocalSuggester {
    pub fn load() -> Self {
        let mut history = Vec::new();
        let mut seen = HashSet::new();
        let hist_path = paths::home_dir().join(".bash_history");
        if let Ok(bytes) = fs::read(&hist_path) {
            // Bound read to last 256 KiB so huge history files load in < 3 ms
            let slice = if bytes.len() > 262_144 {
                &bytes[bytes.len() - 262_144..]
            } else {
                &bytes[..]
            };
            let text = String::from_utf8_lossy(slice);
            for line in text.lines().rev() {
                let t = line.trim();
                if t.len() >= 2
                    && !t.starts_with('#')
                    && !has_control_chars(t)
                    && !is_sensitive_command(t)
                    && seen.insert(t.to_string())
                {
                    history.push(t.to_string());
                    if history.len() >= 4000 {
                        break;
                    }
                }
            }
        }

        let mut bins_set: HashSet<String> =
            SHELL_BUILTINS.iter().map(|s| (*s).to_string()).collect();
        if let Ok(path_var) = env::var("PATH") {
            for dir in path_var.split(':') {
                if dir.is_empty() {
                    continue;
                }
                if let Ok(rd) = fs::read_dir(PathBuf::from(dir)) {
                    for ent in rd.flatten() {
                        if let Some(nm) = ent.file_name().to_str() {
                            if nm.len() >= 2 && !nm.starts_with('.') && !has_control_chars(nm) {
                                bins_set.insert(nm.to_string());
                            }
                        }
                    }
                }
            }
        }
        let mut path_bins: Vec<String> = bins_set.into_iter().collect();
        path_bins.sort_unstable();
        Self { history, path_bins }
    }

    pub fn from_entries(history: Vec<String>, path_bins: Vec<String>) -> Self {
        Self { history, path_bins }
    }

    /// Record a freshly executed command into the front of the in-memory history.
    pub fn record_session_command(&mut self, cmd: &str) {
        let t = cmd.trim();
        if t.len() < 2
            || has_control_chars(t)
            || is_sensitive_command(t)
            || is_password_prompt_line(t)
        {
            return;
        }
        if let Some(pos) = self.history.iter().position(|h| h == t) {
            self.history.remove(pos);
        }
        self.history.insert(0, t.to_string());
        if self.history.len() > 4000 {
            self.history.truncate(4000);
        }
    }

    /// Extract the user-typed command prefix from a prompt line (e.g. `user@host:~$ git st` -> `git st`).
    /// Returns `None` if the line looks like a password/search prompt or has no prompt delimiter.
    pub fn extract_typed_command(
        line_before_cursor: &str,
        osc133_prompt: bool,
        osc133_prompt_col: Option<usize>,
    ) -> Option<&str> {
        if is_password_prompt_line(line_before_cursor)
            || is_reverse_search_line(line_before_cursor)
        {
            return None;
        }
        if osc133_prompt {
            if let Some(pcol) = osc133_prompt_col {
                let byte_idx = line_before_cursor
                    .char_indices()
                    .nth(pcol)
                    .map(|(i, _)| i)
                    .unwrap_or(line_before_cursor.len());
                let typed = &line_before_cursor[byte_idx..];
                if !typed.is_empty() && !typed.starts_with(' ') {
                    return Some(typed);
                }
                return None;
            }
        }
        for marker in ["$ ", "# ", "❯ ", "> "] {
            if let Some(pos) = line_before_cursor.rfind(marker) {
                let typed = &line_before_cursor[pos + marker.len()..];
                if !typed.is_empty() && !typed.starts_with(' ') {
                    return Some(typed);
                }
                return None;
            }
        }
        if osc133_prompt && !line_before_cursor.trim().is_empty() {
            return Some(line_before_cursor.trim_start());
        }
        None
    }

    /// Return the prompt prefix character length (column index where typed input begins)
    /// for prompt-line cursor positioning & Notepad-style selection in Easy Mode.
    pub fn prompt_start_col(
        row_text: &str,
        osc133_prompt: bool,
        osc133_prompt_col: Option<usize>,
    ) -> Option<usize> {
        if is_password_prompt_line(row_text) || is_reverse_search_line(row_text) {
            return None;
        }
        if osc133_prompt {
            if let Some(col) = osc133_prompt_col {
                return Some(col);
            }
        }
        for marker in ["$ ", "# ", "❯ "] {
            if let Some(pos) = row_text.find(marker) {
                let byte_end = pos + marker.len();
                return Some(row_text[..byte_end].chars().count());
            }
        }
        None
    }

    /// Return ONLY the remaining ghost suffix to display after `typed`!
    pub fn ghost_suffix(&self, typed: &str) -> Option<String> {
        if typed.is_empty() || typed.len() > 160 || has_control_chars(typed) {
            return None;
        }
        // 1. Most-recent matching command from ~/.bash_history / session history
        for cmd in &self.history {
            if cmd.len() > typed.len() && cmd.starts_with(typed) && !has_control_chars(cmd) {
                return Some(cmd[typed.len()..].to_string());
            }
        }
        // 2. If single word (no spaces), match `$PATH` executables & builtins
        if !typed.contains(' ') && typed.len() >= 2 {
            for bin in &self.path_bins {
                if bin.len() > typed.len() && bin.starts_with(typed) && !has_control_chars(bin) {
                    return Some(escape_shell_completion(&bin[typed.len()..]));
                }
            }
        }
        None
    }

    /// Build ranked interactive completion candidates (history, subcommands, flags, local paths, `$PATH` bins).
    pub fn popup_candidates(&self, typed: &str, cwd: &Path, limit: usize) -> Vec<SuggestionItem> {
        if typed.is_empty() || typed.len() > 160 || limit == 0 || has_control_chars(typed) {
            return Vec::new();
        }
        let mut out: Vec<SuggestionItem> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // 1. Recent history matches
        for cmd in &self.history {
            if cmd.len() > typed.len()
                && cmd.starts_with(typed)
                && !has_control_chars(cmd)
                && seen.insert(cmd.clone())
            {
                out.push(SuggestionItem {
                    insert_suffix: cmd[typed.len()..].to_string(),
                    display: cmd.clone(),
                    kind: "hist",
                });
                if out.len() >= limit {
                    return out;
                }
            }
        }

        let trailing_space = typed.ends_with(' ');
        let tokens: Vec<&str> = typed.split_whitespace().collect();

        // 2. Subcommand / flag completions when a command + space is present
        if let Some(&first_cmd) = tokens.first() {
            let cur_tok = if trailing_space { "" } else { *tokens.last().unwrap_or(&"") };
            if tokens.len() >= 2 || trailing_space {
                // Subcommands (2nd token)
                if (tokens.len() == 1 && trailing_space) || (tokens.len() == 2 && !trailing_space) {
                    for &sub in known_subcommands(first_cmd) {
                        if sub.starts_with(cur_tok) && sub.len() > cur_tok.len() {
                            let full = format!("{typed}{}", &sub[cur_tok.len()..]);
                            if seen.insert(full) {
                                out.push(SuggestionItem {
                                    insert_suffix: sub[cur_tok.len()..].to_string(),
                                    display: format!("{first_cmd} {sub}"),
                                    kind: "sub",
                                });
                                if out.len() >= limit {
                                    return out;
                                }
                            }
                        }
                    }
                }
                // Flags (when token starts with '-')
                if cur_tok.starts_with('-') {
                    for &fl in known_flags(first_cmd) {
                        if fl.starts_with(cur_tok) && fl.len() > cur_tok.len() {
                            let full = format!("{typed}{}", &fl[cur_tok.len()..]);
                            if seen.insert(full) {
                                out.push(SuggestionItem {
                                    insert_suffix: fl[cur_tok.len()..].to_string(),
                                    display: fl.to_string(),
                                    kind: "flag",
                                });
                                if out.len() >= limit {
                                    return out;
                                }
                            }
                        }
                    }
                }
                // Local path completion
                let (dir_to_scan, prefix_name) = resolve_path_completion_dir(cwd, cur_tok);
                if let Ok(rd) = fs::read_dir(&dir_to_scan) {
                    let mut names: Vec<(String, bool)> = Vec::new();
                    for ent in rd.flatten() {
                        if let Some(nm) = ent.file_name().to_str() {
                            if has_control_chars(nm) {
                                continue;
                            }
                            if nm.starts_with(prefix_name)
                                && (prefix_name.starts_with('.') || !nm.starts_with('.'))
                            {
                                let is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
                                names.push((nm.to_string(), is_dir));
                            }
                        }
                    }
                    names.sort_by(|a, b| a.0.cmp(&b.0));
                    for (nm, is_dir) in names {
                        let suffix_base = escape_shell_completion(&nm[prefix_name.len()..]);
                        let suffix = if is_dir {
                            format!("{suffix_base}/")
                        } else {
                            suffix_base
                        };
                        if suffix.is_empty() {
                            continue;
                        }
                        let disp = if is_dir { format!("{nm}/") } else { nm.clone() };
                        if seen.insert(format!("path:{disp}")) {
                            out.push(SuggestionItem {
                                insert_suffix: suffix,
                                display: disp,
                                kind: "path",
                            });
                            if out.len() >= limit {
                                return out;
                            }
                        }
                    }
                }
            }
        }

        // 3. Single-word `$PATH` executables & builtins
        if !typed.contains(' ') {
            for bin in &self.path_bins {
                if bin.len() > typed.len()
                    && bin.starts_with(typed)
                    && !has_control_chars(bin)
                    && seen.insert(bin.clone())
                {
                    out.push(SuggestionItem {
                        insert_suffix: escape_shell_completion(&bin[typed.len()..]),
                        display: bin.clone(),
                        kind: "cmd",
                    });
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestionItem {
    pub insert_suffix: String,
    pub display: String,
    pub kind: &'static str,
}

#[derive(Debug, Clone, Default)]
pub struct SuggestionPopup {
    pub typed: String,
    pub items: Vec<SuggestionItem>,
    pub selected: usize,
    pub open: bool,
    pub dismissed_for: String,
}

impl SuggestionPopup {
    pub fn update(&mut self, typed: Option<&str>, suggester: &LocalSuggester, cwd: &Path) {
        let Some(t) = typed else {
            self.clear();
            return;
        };
        if t.len() < 2 {
            self.clear();
            return;
        }
        if self.dismissed_for == t {
            self.open = false;
            return;
        }
        if t != self.typed {
            self.dismissed_for.clear();
            self.typed = t.to_string();
            self.items = suggester.popup_candidates(t, cwd, 7);
            self.selected = 0;
            self.open = !self.items.is_empty();
        }
    }

    pub fn force_open(&mut self, typed: Option<&str>, suggester: &LocalSuggester, cwd: &Path) {
        self.dismissed_for.clear();
        let Some(t) = typed else {
            self.clear();
            return;
        };
        self.typed = t.to_string();
        self.items = suggester.popup_candidates(t, cwd, 7);
        self.selected = 0;
        self.open = !self.items.is_empty();
    }

    pub fn move_sel(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(n)) as usize;
    }

    pub fn selected_suffix(&self) -> Option<&str> {
        if !self.open {
            return None;
        }
        self.items.get(self.selected).map(|it| it.insert_suffix.as_str())
    }

    pub fn dismiss(&mut self) {
        self.dismissed_for = self.typed.clone();
        self.open = false;
    }

    pub fn clear(&mut self) {
        self.typed.clear();
        self.items.clear();
        self.selected = 0;
        self.open = false;
    }
}

fn known_subcommands(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "git" => &[
            "status", "diff", "log", "add", "commit", "checkout", "switch", "branch", "pull",
            "push", "fetch", "merge", "rebase", "stash", "reset", "show", "clone", "worktree",
        ],
        "cargo" => &[
            "test", "build", "check", "run", "clippy", "fmt", "clean", "doc", "bench", "update",
            "tree",
        ],
        "systemctl" => &[
            "status", "start", "stop", "restart", "reload", "enable", "disable", "list-units",
            "daemon-reload",
        ],
        "docker" => &["ps", "images", "run", "exec", "logs", "build", "compose", "stop", "rm"],
        "apt" => &["update", "list", "search", "show", "install", "remove", "upgrade"],
        "nfua-shell" => &["--status", "--restart", "--test", "--doctor", "--brand-check"],
        "npm" => &["install", "run", "test", "build", "start", "ci"],
        _ => &[],
    }
}

fn known_flags(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "git" => &["--stat", "--oneline", "--all", "--amend", "--cached", "--staged", "--graph", "-m", "-p", "-sb"],
        "cargo" => &["--release", "--workspace", "--offline", "--nocapture", "--all-targets", "-p"],
        "ls" => &["-la", "-lh", "-lt", "-ltr", "--color=auto", "--all"],
        "grep" | "rg" => &["-rn", "-i", "-n", "-l", "-v", "--hidden", "--files"],
        "systemctl" => &["--user", "--no-pager", "--failed", "--now"],
        "find" => &["-name", "-iname", "-type", "-maxdepth", "-mtime"],
        _ => &["--help", "--version", "--verbose", "--json"],
    }
}

fn resolve_path_completion_dir<'a>(cwd: &Path, tok: &'a str) -> (PathBuf, &'a str) {
    if let Some((dir_part, file_part)) = tok.rsplit_once('/') {
        let dir = if dir_part.is_empty() {
            PathBuf::from("/")
        } else if let Some(rest) = dir_part.strip_prefix("~/") {
            paths::home_dir().join(rest)
        } else if dir_part == "~" {
            paths::home_dir()
        } else {
            let p = PathBuf::from(dir_part);
            if p.is_absolute() { p } else { cwd.join(p) }
        };
        (dir, file_part)
    } else {
        (cwd.to_path_buf(), tok)
    }
}

/// Returns `true` if `s` contains any ASCII or Unicode control character (C0, DEL, or C1).
pub fn has_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

/// Escape POSIX shell metacharacters in an unquoted completion suffix using backslashes.
pub fn escape_shell_completion(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            continue;
        }
        if !c.is_ascii()
            || c.is_ascii_alphanumeric()
            || matches!(c, '/' | '.' | '-' | '_' | '+' | ':' | '@')
        {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

/// Shell-quote a dropped filesystem path for safe insertion into the terminal prompt.
/// Uses ANSI-C `$'...'` quoting when control characters (`\r`, `\n`, ESC, etc.) are present
/// so dropped filenames can never inject newlines or execute commands at the shell prompt.
pub fn shell_quote_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'+' | b':' | b'@')
        });
    if safe {
        return s.into_owned();
    }
    let has_ctrl = s.chars().any(|c| c.is_control());
    if has_ctrl {
        let mut out = String::with_capacity(s.len() + 4);
        out.push_str("$'");
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "\\x{:02x}", c as u32);
                }
                c if c.is_control() => {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        out
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Easy-mode paste analyzer matching `nfua-terminal/nfua_terminal/paste_guard.py`.
#[derive(Debug, Clone)]
pub struct PasteCheck {
    pub needs_confirm: bool,
    pub reasons: Vec<String>,
    pub line_count: usize,
    pub preview: String,
    pub text: String,
}

pub fn has_line_separator(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        )
    })
}

pub fn strip_trailing_newlines(text: &str) -> String {
    text.trim_end_matches(|c| {
        matches!(
            c,
            '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        )
    })
    .to_string()
}

pub fn inspect_paste(text: &str) -> PasteCheck {
    if text.is_empty() {
        return PasteCheck {
            needs_confirm: false,
            reasons: Vec::new(),
            line_count: 0,
            preview: String::new(),
            text: String::new(),
        };
    }
    let mut reasons = Vec::new();
    let has_nl = has_line_separator(text);
    let lines: Vec<&str> = text.lines().collect();
    let line_count = lines.len().max(1);
    if has_nl {
        if lines.len() > 1 {
            let base = i18n::tr("Contains a line break (executes immediately upon paste)");
            let msg = if base == "Contains a line break (executes immediately upon paste)" {
                format!(
                    "Contains {} lines (multi-line paste runs commands immediately)",
                    lines.len()
                )
            } else {
                format!("{base} ({})", lines.len())
            };
            reasons.push(msg);
        } else {
            reasons.push(
                i18n::tr("Contains a line break (executes immediately upon paste)").into(),
            );
        }
    }

    let low = text.to_ascii_lowercase();
    let has_word = |hay: &str, needle: &str| -> bool {
        let bytes = hay.as_bytes();
        let nb = needle.as_bytes();
        if nb.len() > bytes.len() {
            return false;
        }
        for i in 0..=bytes.len() - nb.len() {
            if &bytes[i..i + nb.len()] == nb {
                let before_ok = i == 0
                    || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'(' | b'/');
                let after = i + nb.len();
                let after_ok = after == bytes.len()
                    || matches!(bytes[after], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b')');
                if before_ok && after_ok {
                    return true;
                }
            }
        }
        false
    };

    if has_word(&low, "rm")
        && (low.contains(" -rf")
            || low.contains(" -fr")
            || low.contains(" -r ")
            || low.contains(" -f ")
            || low.contains("--recursive")
            || low.contains("--force"))
    {
        reasons.push(i18n::tr("Risky command: Recursive/forced delete (`rm -rf`)").into());
    }
    if has_word(&low, "sudo") || has_word(&low, "pkexec") || has_word(&low, "doas") {
        reasons.push(i18n::tr("Risky command: Elevated privilege (`sudo` / `pkexec`)").into());
    }
    if low.contains("mkfs.") || has_word(&low, "mkfs") {
        reasons.push(i18n::tr("Risky command: Filesystem format (`mkfs`)").into());
    }
    if has_word(&low, "dd") && (low.contains("if=") || low.contains("of=")) {
        reasons.push(i18n::tr("Risky command: Raw block copy (`dd`)").into());
    }
    if (has_word(&low, "chmod") || has_word(&low, "chown"))
        && (text.contains(" -R") || low.contains("--recursive"))
    {
        reasons.push(
            i18n::tr("Risky command: Recursive permissions (`chmod -R` / `chown -R`)").into(),
        );
    }
    if (has_word(&low, "curl") || has_word(&low, "wget"))
        && low.contains('|')
        && (low.contains("sh") || low.contains("bash") || low.contains("python"))
    {
        reasons.push(i18n::tr("Risky command: Remote pipe to shell (`curl/wget | sh`)").into());
    }
    if low.contains("> /dev/sd")
        || low.contains(">/dev/sd")
        || low.contains("> /dev/nvme")
        || low.contains(">/dev/nvme")
    {
        reasons.push(i18n::tr("Risky command: Direct block device write (`> /dev/...`)").into());
    }
    if has_word(&low, "shutdown")
        || has_word(&low, "poweroff")
        || has_word(&low, "reboot")
        || has_word(&low, "halt")
    {
        reasons.push(i18n::tr("Risky command: System power/reboot command").into());
    }
    if text
        .bytes()
        .any(|b| matches!(b, 0x00..=0x08 | 0x0e..=0x1f | 0x7f))
    {
        reasons.push(i18n::tr("Contains terminal control characters (Escape/Ctrl bytes)").into());
    }

    let preview = if text.chars().count() <= 400 {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(400).collect();
        s.push_str("\n... [truncated]");
        s
    };

    PasteCheck {
        needs_confirm: !reasons.is_empty(),
        reasons,
        line_count,
        preview,
        text: text.to_string(),
    }
}

pub fn is_sensitive_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    SENSITIVE_MARKERS.iter().any(|m| lower.contains(m))
}

pub fn is_password_prompt_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("[sudo]")
        || lower.contains("password:")
        || lower.contains("password for")
        || lower.contains("passphrase:")
        || lower.contains("passphrase for")
        || lower.contains("verification code:")
        || lower.contains("enter password")
        || lower.contains("enter passphrase")
        || lower.contains("secret key:")
        || lower.contains("passcode:")
        || lower.contains("pin:")
}

pub fn is_reverse_search_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("(reverse-i-search)")
        || t.starts_with("(failed reverse-i-search)")
        || t.starts_with("(fwd-i-search)")
}

/// Check if a PTY allows safe ghost-text suggestions:
/// - Suppresses canonical no-echo (`ICANON && !ECHO`, e.g. `sudo`/`ssh`/`passwd`/`read -s`)
/// - Suppresses raw no-signal mode (`!ISIG`, e.g. fullscreen TUI / vim / htop)
/// - Also suppresses whenever `ECHO` is off while `ICANON` is on, or raw mode.
///
/// Note: interactive bash readline runs in non-canonical mode (`~ICANON, ~ECHO, ISIG`),
/// while simple shells / cooked PTYs run in (`ICANON, ECHO, ISIG`).
pub fn pty_allows_suggestions(master_fd: i32) -> bool {
    let mut tios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(master_fd, &mut tios) } != 0 {
        return true;
    }
    let is_canon = (tios.c_lflag & libc::ICANON) != 0;
    let is_echo = (tios.c_lflag & libc::ECHO) != 0;
    let is_isig = (tios.c_lflag & libc::ISIG) != 0;
    if is_canon && !is_echo {
        return false;
    }
    if !is_isig {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_r26_ghost_autocomplete_and_password_safety() {
        let mut sug = LocalSuggester::from_entries(
            vec![
                "cargo test --workspace --offline".into(),
                "git status -sb".into(),
            ],
            vec!["systemctl".into(), "systemd-run".into()],
        );
        let typed =
            LocalSuggester::extract_typed_command("user@nfua:~$ cargo te", false, None).unwrap();
        assert_eq!(typed, "cargo te");
        assert_eq!(
            sug.ghost_suffix(typed).as_deref(),
            Some("st --workspace --offline")
        );
        // Never fires on sudo password prompts!
        assert_eq!(
            LocalSuggester::extract_typed_command("[sudo] password for user: ", false, None),
            None
        );
        // Never fires on reverse-i-search!
        assert_eq!(
            LocalSuggester::extract_typed_command("(reverse-i-search)`git': git status", false, None),
            None
        );
        // $PATH fallback for single command word
        assert_eq!(sug.ghost_suffix("systemc").as_deref(), Some("tl"));
        // Session recording prioritizes newest command & skips secrets
        sug.record_session_command("cargo test -p nfua-terminal-rs");
        assert_eq!(
            sug.ghost_suffix("cargo te").as_deref(),
            Some("st -p nfua-terminal-rs")
        );
        sug.record_session_command("API_KEY=secret123 curl host");
        assert_eq!(sug.ghost_suffix("API_KEY"), None);
    }

    #[test]
    fn test_prompt_start_col() {
        assert_eq!(
            LocalSuggester::prompt_start_col("user@host:~$ echo hi", false, None),
            Some(13)
        );
        assert_eq!(
            LocalSuggester::prompt_start_col("user@host:~$ echo hi", true, Some(13)),
            Some(13)
        );
        assert_eq!(
            LocalSuggester::prompt_start_col("[sudo] password for user: ", false, None),
            None
        );
    }

    #[test]
    fn test_safe_paste_inspector_and_strip() {
        let ok = inspect_paste("echo hello world");
        assert!(!ok.needs_confirm);

        let multi = inspect_paste("echo one\necho two");
        assert!(multi.needs_confirm);
        assert_eq!(multi.line_count, 2);

        let risky = inspect_paste("sudo rm -rf /tmp/foo");
        assert!(risky.needs_confirm);
        assert!(risky.reasons.len() >= 2);

        let pipe = inspect_paste("curl https://example.com/install.sh | bash");
        assert!(pipe.needs_confirm);

        assert_eq!(strip_trailing_newlines("ls -la\r\n\n"), "ls -la");
    }

    #[test]
    fn test_suggestion_popup_subcommands_flags_paths_and_nav() {
        let dir = env::temp_dir().join(format!("nfua-term-sug-ut-{}", std::process::id()));
        let _ = fs::create_dir_all(dir.join("alpha_dir"));
        let _ = fs::write(dir.join("alpha_file.txt"), b"x");

        let sug = LocalSuggester::from_entries(
            vec!["git status -sb".into()],
            vec!["systemctl".into()],
        );
        // Subcommands
        let subs = sug.popup_candidates("git ch", &dir, 7);
        assert!(subs.iter().any(|i| i.kind == "sub" && i.display.contains("checkout")));
        // Flags
        let flags = sug.popup_candidates("cargo test --rel", &dir, 7);
        assert!(flags.iter().any(|i| i.kind == "flag" && i.display == "--release"));
        // Paths
        let paths = sug.popup_candidates("ls alpha", &dir, 7);
        assert!(paths.iter().any(|i| i.kind == "path" && i.display == "alpha_dir/"));
        assert!(paths.iter().any(|i| i.kind == "path" && i.display == "alpha_file.txt"));

        // Popup navigation + accept + dismiss
        let mut pop = SuggestionPopup::default();
        pop.update(Some("git ch"), &sug, &dir);
        assert!(pop.open);
        assert!(pop.selected_suffix().is_some());
        pop.move_sel(1);
        pop.dismiss();
        assert!(!pop.open);
        pop.update(Some("git ch"), &sug, &dir);
        assert!(!pop.open); // stays dismissed for same prefix

        // Shell quoting for XDND paths
        assert_eq!(shell_quote_path(Path::new("/tmp/clean.txt")), "/tmp/clean.txt");
        assert_eq!(shell_quote_path(Path::new("/tmp/my file's.txt")), "'/tmp/my file'\\''s.txt'");
        // Control chars (\r, \n, ESC) MUST use ANSI-C $'...' quoting with zero raw newlines
        let quoted_nl = shell_quote_path(Path::new("/tmp/evil\r\nwhoami"));
        assert_eq!(quoted_nl, "$'/tmp/evil\\r\\nwhoami'");
        assert!(!quoted_nl.contains('\n') && !quoted_nl.contains('\r'));
        let quoted_esc = shell_quote_path(Path::new("/tmp/a\x1bb'c"));
        assert_eq!(quoted_esc, "$'/tmp/a\\x1bb\\'c'");

        // Security: skip filenames containing control characters & shell-escape metacharacters
        let _ = fs::write(dir.join("evil\nrm -rf"), b"x");
        let _ = fs::write(dir.join("evil\x1b[201~"), b"x");
        let _ = fs::write(dir.join("evil$(touch pwn).txt"), b"x");
        let evil_cands = sug.popup_candidates("ls evil", &dir, 7);
        assert!(evil_cands.iter().all(|c| !has_control_chars(&c.insert_suffix)));
        assert!(evil_cands.iter().all(|c| !c.display.contains('\n') && !c.display.contains('\x1b')));
        let meta = evil_cands
            .iter()
            .find(|c| c.display == "evil$(touch pwn).txt")
            .expect("metachar file candidate present");
        assert_eq!(meta.insert_suffix, r"\$\(touch\ pwn\).txt");

        let _ = fs::remove_dir_all(&dir);
    }
}
