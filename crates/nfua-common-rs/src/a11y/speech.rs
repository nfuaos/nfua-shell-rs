//! Pure-Rust Speech Dispatcher (SSIP) Unix-socket client with safe `spd-say` fallback.
//!
//! Speaks over `$SPEECHD_ADDRESS` or `$XDG_RUNTIME_DIR/speech-dispatcher/speechd.sock`
//! using bounded non-blocking-safe timeouts (`150 ms`), strict SSIP control-character
//! and dot-terminator sanitization, zero-Russian locale enforcement, and an in-memory
//! `test_mode` recorder so tests never emit audio or spawn subprocesses.

use crate::i18n;
use crate::paths;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_millis(150);

/// Resolve the Speech Dispatcher Unix socket path (`$SPEECHD_ADDRESS` or
/// `$XDG_RUNTIME_DIR/speech-dispatcher/speechd.sock`).
pub fn default_socket_path() -> PathBuf {
    if let Ok(addr) = env::var("SPEECHD_ADDRESS") {
        if let Some(p) = parse_speechd_address(&addr) {
            return p;
        }
    }
    paths::runtime_dir()
        .join("speech-dispatcher")
        .join("speechd.sock")
}

/// Parse a `SPEECHD_ADDRESS` value such as `unix_socket:/run/user/1000/speech-dispatcher/speechd.sock`.
pub fn parse_speechd_address(addr: &str) -> Option<PathBuf> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_path = trimmed
        .strip_prefix("unix_socket:")
        .or_else(|| trimmed.strip_prefix("unix:"))
        .unwrap_or(trimmed)
        .trim();
    if raw_path.is_empty() || !raw_path.starts_with('/') {
        return None;
    }
    Some(PathBuf::from(raw_path))
}

/// Sanitize a single SSIP token (username, client name, connection name).
pub fn sanitize_ssip_token(raw: &str, fallback: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(48)
        .collect();
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

/// Resolve and sanitize a speech language code, enforcing the NFUA zero-Russian policy.
pub fn sanitize_ssip_language(lang: Option<&str>) -> String {
    if let Some(raw) = lang {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !i18n::is_blocked_locale_tag(trimmed) {
            if let Some(meta) = i18n::try_resolve_locale(trimmed) {
                return meta.code.to_string();
            }
        }
    }
    let active = i18n::active_locale();
    if i18n::is_blocked_locale_tag(&active) {
        i18n::DEFAULT_LOCALE.to_string()
    } else {
        active
    }
}

/// Sanitize spoken text per SSIP RFC:
/// - Replaces `\r`, `\n`, `\t` with spaces and collapses whitespace so embedded
///   newlines/commands cannot terminate `SPEAK` early or inject SSIP directives.
/// - Strips all remaining ASCII/Unicode control characters (`0x00..=0x1f`, `0x7f`, C1).
/// - Dot-stuffs a leading `.` (including a lone `"."`) so the payload can never
///   be confused with the SSIP `\r\n.\r\n` data terminator.
pub fn sanitize_ssip_text(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t' | ' ') {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }
    while normalized.ends_with(' ') {
        normalized.pop();
    }
    if normalized.starts_with('.') {
        normalized.insert(0, '.');
    }
    normalized
}

/// Format the exact wire lines (without trailing `\r\n`) for an SSIP `SPEAK` utterance.
pub fn format_ssip_speak_lines(raw: &str) -> Vec<String> {
    let body = sanitize_ssip_text(raw);
    if body.is_empty() {
        return Vec::new();
    }
    vec!["SPEAK".to_string(), body, ".".to_string()]
}

/// Format the exact SSIP handshake `SET SELF ...` wire lines.
pub fn format_ssip_session_lines(client_name: &str, lang: &str, rate: i32) -> Vec<String> {
    let app = sanitize_ssip_token(client_name, "nfua-app");
    let safe_lang = sanitize_ssip_language(Some(lang));
    let safe_rate = rate.clamp(-100, 100);
    vec![
        format!("SET SELF CLIENT_NAME nfua:{app}:main"),
        format!("SET SELF LANGUAGE {safe_lang}"),
        format!("SET SELF RATE {safe_rate}"),
    ]
}

/// Pure-Rust Speech Dispatcher (SSIP) client.
#[derive(Debug)]
pub struct SpeechClient {
    app_name: String,
    sock_path: PathBuf,
    language: String,
    rate: i32,
    test_mode: bool,
    allow_spd_say_fallback: bool,
    stream: Option<UnixStream>,
    configured_on_stream: bool,
    recorded: Vec<String>,
}

impl SpeechClient {
    pub fn new(app_name: impl Into<String>) -> Self {
        Self::with_socket(app_name, default_socket_path())
    }

    pub fn with_socket(app_name: impl Into<String>, sock_path: PathBuf) -> Self {
        Self {
            app_name: app_name.into(),
            sock_path,
            language: sanitize_ssip_language(None),
            rate: 0,
            test_mode: false,
            allow_spd_say_fallback: true,
            stream: None,
            configured_on_stream: false,
            recorded: Vec::new(),
        }
    }

    /// Create an isolated in-memory client for unit tests (never opens sockets or spawns binaries).
    pub fn new_test(app_name: impl Into<String>) -> Self {
        let mut client = Self::with_socket(app_name, PathBuf::from("/nonexistent/speechd.sock"));
        client.test_mode = true;
        client.allow_spd_say_fallback = false;
        client
    }

    pub fn set_test_mode(&mut self, enabled: bool) {
        self.test_mode = enabled;
        if enabled {
            self.allow_spd_say_fallback = false;
            self.stream = None;
            self.configured_on_stream = false;
        }
    }

    pub fn is_test_mode(&self) -> bool {
        self.test_mode
    }

    pub fn set_allow_spd_say_fallback(&mut self, allow: bool) {
        self.allow_spd_say_fallback = allow;
    }

    pub fn socket_path(&self) -> &Path {
        &self.sock_path
    }

    pub fn rate(&self) -> i32 {
        self.rate
    }

    pub fn language(&self) -> &str {
        &self.language
    }

    /// Set speech rate (`-100..=100`).
    pub fn set_rate(&mut self, rate: i32) {
        let clamped = rate.clamp(-100, 100);
        if self.rate != clamped {
            self.rate = clamped;
            self.configured_on_stream = false;
        }
    }

    /// Set speech language (`None` follows `i18n::active_locale()`; Russian is rejected).
    pub fn set_language(&mut self, lang: Option<&str>) {
        let resolved = sanitize_ssip_language(lang);
        if self.language != resolved {
            self.language = resolved;
            self.configured_on_stream = false;
        }
    }

    /// Return all SSIP wire lines recorded in `test_mode`.
    pub fn recorded_commands(&self) -> &[String] {
        &self.recorded
    }

    pub fn clear_recorded(&mut self) {
        self.recorded.clear();
    }

    /// Speak `text` via SSIP (or record SSIP wire lines in `test_mode`).
    pub fn speak(&mut self, text: &str) -> Result<(), String> {
        let speak_lines = format_ssip_speak_lines(text);
        if speak_lines.is_empty() {
            return Ok(());
        }

        if self.test_mode {
            if !self.configured_on_stream {
                self.recorded.extend(format_ssip_session_lines(
                    &self.app_name,
                    &self.language,
                    self.rate,
                ));
                self.configured_on_stream = true;
            }
            self.recorded.extend(speak_lines);
            return Ok(());
        }

        match self.send_ssip_speak(&speak_lines) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.stream = None;
                self.configured_on_stream = false;
                if self.can_spawn_spd_say() {
                    self.spawn_spd_say_speak(&speak_lines[1])
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Cancel active queued speech (`CANCEL SELF`).
    pub fn cancel(&mut self) -> Result<(), String> {
        if self.test_mode {
            self.recorded.push("CANCEL SELF".to_string());
            return Ok(());
        }

        match self.send_ssip_command("CANCEL SELF") {
            Ok(()) => Ok(()),
            Err(err) => {
                self.stream = None;
                self.configured_on_stream = false;
                if self.can_spawn_spd_say() {
                    self.spawn_spd_say_cancel()
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Close any open SSIP socket cleanly (`QUIT`).
    pub fn close(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = stream.write_all(b"QUIT\r\n");
        }
        self.configured_on_stream = false;
    }

    fn can_spawn_spd_say(&self) -> bool {
        self.allow_spd_say_fallback && !self.test_mode && !cfg!(test) && !paths::in_test()
    }

    fn ensure_connected(&mut self) -> Result<(), String> {
        if self.stream.is_none() {
            let stream = UnixStream::connect(&self.sock_path)
                .map_err(|e| format!("connect {}: {e}", self.sock_path.display()))?;
            stream
                .set_read_timeout(Some(IO_TIMEOUT))
                .map_err(|e| format!("set_read_timeout: {e}"))?;
            stream
                .set_write_timeout(Some(IO_TIMEOUT))
                .map_err(|e| format!("set_write_timeout: {e}"))?;
            self.stream = Some(stream);
            self.configured_on_stream = false;
        }

        if !self.configured_on_stream {
            let setup = format_ssip_session_lines(&self.app_name, &self.language, self.rate);
            for cmd in &setup {
                self.write_command_and_expect_ok(cmd)?;
            }
            self.configured_on_stream = true;
        }
        Ok(())
    }

    fn send_ssip_speak(&mut self, speak_lines: &[String]) -> Result<(), String> {
        self.ensure_connected()?;
        // SSIP sequence: `SPEAK` -> 230 OK RECEIVING DATA, then payload lines + `.` -> 225 OK MESSAGE QUEUED.
        self.write_command_and_expect_ok(&speak_lines[0])?;
        {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| "ssip socket closed".to_string())?;
            for line in &speak_lines[1..] {
                stream
                    .write_all(format!("{line}\r\n").as_bytes())
                    .map_err(|e| format!("write ssip body: {e}"))?;
            }
            stream
                .flush()
                .map_err(|e| format!("flush ssip body: {e}"))?;
        }
        self.read_ssip_reply()
    }

    fn send_ssip_command(&mut self, cmd: &str) -> Result<(), String> {
        self.ensure_connected()?;
        self.write_command_and_expect_ok(cmd)
    }

    fn write_command_and_expect_ok(&mut self, cmd: &str) -> Result<(), String> {
        {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| "ssip socket closed".to_string())?;
            stream
                .write_all(format!("{cmd}\r\n").as_bytes())
                .map_err(|e| format!("write ssip '{cmd}': {e}"))?;
            stream
                .flush()
                .map_err(|e| format!("flush ssip '{cmd}': {e}"))?;
        }
        self.read_ssip_reply()
    }

    fn read_ssip_reply(&mut self) -> Result<(), String> {
        let stream = self
            .stream
            .as_ref()
            .ok_or_else(|| "ssip socket closed".to_string())?;
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("read ssip reply: {e}"))?;
            if n == 0 {
                return Err("ssip server closed connection".to_string());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            let bytes = trimmed.as_bytes();
            if bytes.len() >= 4 && bytes[..3].iter().all(u8::is_ascii_digit) {
                let code: u16 = trimmed[..3].parse().unwrap_or(500);
                // SSIP multi-line status uses `<num>-` until final `<num> `.
                if bytes[3] == b'-' {
                    continue;
                }
                if (200..300).contains(&code) {
                    return Ok(());
                }
                return Err(format!("ssip error {trimmed}"));
            }
        }
    }

    fn spawn_spd_say_speak(&self, safe_text: &str) -> Result<(), String> {
        let mut cmd = Command::new("spd-say");
        cmd.arg("-l")
            .arg(&self.language)
            .arg("-r")
            .arg(self.rate.clamp(-100, 100).to_string())
            .arg("--")
            .arg(safe_text)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        paths::spawn_reaped(&mut cmd)
            .map(|_| ())
            .map_err(|e| format!("spawn spd-say: {e}"))
    }

    fn spawn_spd_say_cancel(&self) -> Result<(), String> {
        let mut cmd = Command::new("spd-say");
        cmd.arg("-C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        paths::spawn_reaped(&mut cmd)
            .map(|_| ())
            .map_err(|e| format!("spawn spd-say -C: {e}"))
    }
}

impl Drop for SpeechClient {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_ssip_sanitization_strips_controls_and_escapes_dots() {
        assert_eq!(sanitize_ssip_text("  hello\r\n.\nQUIT\x07\x1b  "), "hello . QUIT");
        assert_eq!(sanitize_ssip_text("."), "..");
        assert_eq!(sanitize_ssip_text(".leading dot"), "..leading dot");
        assert_eq!(sanitize_ssip_text("\x00\x01\t\n  "), "");

        let lines = format_ssip_speak_lines("Volume\n.\n80%\x07");
        assert_eq!(lines, vec!["SPEAK", "Volume . 80%", "."]);
        assert!(format_ssip_speak_lines("\n\t\x1b").is_empty());
    }

    #[test]
    fn test_ssip_language_never_allows_russian() {
        assert_ne!(sanitize_ssip_language(Some("ru")), "ru");
        assert_ne!(sanitize_ssip_language(Some("ru_RU.UTF-8")), "ru");
        assert_eq!(sanitize_ssip_language(Some("uk-UA")), "uk");
        assert_eq!(sanitize_ssip_language(Some("de")), "de");
    }

    #[test]
    fn test_speech_client_test_mode_records_exact_ssip_commands() {
        let mut client = SpeechClient::new_test("nfua-settings");
        client.set_language(Some("uk-UA"));
        client.set_rate(25);
        client.speak("Dark, radio button, checked").unwrap();
        client.speak("Volume, slider, 80%").unwrap();
        client.cancel().unwrap();

        assert_eq!(
            client.recorded_commands(),
            &[
                "SET SELF CLIENT_NAME nfua:nfua-settings:main",
                "SET SELF LANGUAGE uk",
                "SET SELF RATE 25",
                "SPEAK",
                "Dark, radio button, checked",
                ".",
                "SPEAK",
                "Volume, slider, 80%",
                ".",
                "CANCEL SELF",
            ]
        );
    }

    #[test]
    fn test_ssip_unix_socket_roundtrip_against_local_listener() {
        let seq = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("nfua-ssip-test-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("speechd.sock");

        let listener = UnixListener::bind(&sock_path).unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut received = Vec::new();
            let mut in_data = false;

            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap();
                if n == 0 {
                    break;
                }
                let clean = line.trim_end_matches(['\r', '\n']).to_string();
                received.push(clean.clone());

                if in_data {
                    if clean == "." {
                        in_data = false;
                        conn.write_all(b"225 OK MESSAGE QUEUED\r\n").unwrap();
                    }
                } else if clean == "SPEAK" {
                    in_data = true;
                    conn.write_all(b"230 OK RECEIVING DATA\r\n").unwrap();
                } else if clean == "QUIT" {
                    let _ = conn.write_all(b"231 HAPPY HACKING\r\n");
                    break;
                } else {
                    conn.write_all(b"200 OK\r\n").unwrap();
                }
            }
            received
        });

        let mut client = SpeechClient::with_socket("nfua-setup", sock_path.clone());
        client.set_allow_spd_say_fallback(false);
        client.set_language(Some("uk"));
        client.set_rate(-15);
        client.speak("Accent colour, button").unwrap();
        client.cancel().unwrap();
        client.close();

        let wire = server.join().unwrap();
        assert_eq!(
            wire,
            vec![
                "SET SELF CLIENT_NAME nfua:nfua-setup:main",
                "SET SELF LANGUAGE uk",
                "SET SELF RATE -15",
                "SPEAK",
                "Accent colour, button",
                ".",
                "CANCEL SELF",
                "QUIT",
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
