//! Computer Management X11 embedding support (`--embed-into SLOT [--embed-top TOP]`).
//!
//! Mirrors `nfua_common/embed.py` and `nfua_common/qt/embed.py`:
//! - Parses `--embed-into` and `--embed-top` (supporting decimal and `0x` hex XIDs).
//! - Takes over fd 1 for the host wire (redirecting stdout to stderr so stray prints never
//!   corrupt the wire) and reads host commands asynchronously from stdin.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use serde_json::json;

pub const EMBED_PROTO: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbedSpec {
    pub slot: u32,
    pub top: u32,
}

fn parse_xid(val: &str) -> Result<u32, String> {
    let s = val.trim();
    let parsed = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        s.parse::<u32>()
    };
    match parsed {
        Ok(id) if id > 0 => Ok(id),
        _ => Err(format!("bad window id {val:?}")),
    }
}

/// Extract `--embed-into` and `--embed-top` from `args` (stopping at `--`).
/// Returns `(Option<EmbedSpec>, remaining_args)`.
pub fn parse_embed_args(args: &[String]) -> Result<(Option<EmbedSpec>, Vec<String>), String> {
    let mut slot: Option<u32> = None;
    let mut top: u32 = 0;
    let mut rest = Vec::with_capacity(args.len());
    let mut i = 0usize;
    let mut after_sep = false;

    while i < args.len() {
        let a = &args[i];
        if !after_sep && a == "--" {
            after_sep = true;
            rest.push(a.clone());
            i += 1;
            continue;
        }
        if !after_sep {
            if let Some(val) = a.strip_prefix("--embed-into=") {
                slot = Some(parse_xid(val).map_err(|e| format!("--embed-into: {e}"))?);
                i += 1;
                continue;
            }
            if a == "--embed-into" {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--embed-into needs a window id".to_string())?;
                slot = Some(parse_xid(val).map_err(|e| format!("--embed-into: {e}"))?);
                i += 2;
                continue;
            }
            if let Some(val) = a.strip_prefix("--embed-top=") {
                top = parse_xid(val).map_err(|e| format!("--embed-top: {e}"))?;
                i += 1;
                continue;
            }
            if a == "--embed-top" {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--embed-top needs a window id".to_string())?;
                top = parse_xid(val).map_err(|e| format!("--embed-top: {e}"))?;
                i += 2;
                continue;
            }
        }
        rest.push(a.clone());
        i += 1;
    }

    Ok((slot.map(|s| EmbedSpec { slot: s, top }), rest))
}

pub enum EmbedMsg {
    Line(String),
    Eof,
}

/// Wire handle when embedded inside Computer Management.
pub struct EmbedWire {
    out: Option<File>,
    pub rx: Receiver<EmbedMsg>,
}

impl EmbedWire {
    pub fn start(_spec: EmbedSpec) -> Result<Self, String> {
        let _ = std::io::stdout().flush();
        // SAFETY: dup(1) copies stdout fd; dup2(2, 1) routes stray stdout writes to stderr.
        let wire_fd = unsafe {
            let fd = libc::dup(1);
            if fd < 0 {
                return Err("dup(1) failed for embed wire".into());
            }
            libc::dup2(2, 1);
            fd
        };
        // SAFETY: `wire_fd` is a valid freshly duplicated file descriptor.
        let out = unsafe { File::from_raw_fd(wire_fd) };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let stdin = std::io::stdin();
            let reader = BufReader::new(stdin.lock());
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        let trimmed = l.trim_end_matches('\r').to_string();
                        if !trimmed.is_empty() && tx.send(EmbedMsg::Line(trimmed)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(EmbedMsg::Eof);
        });
        Ok(Self {
            out: Some(out),
            rx,
        })
    }

    pub fn send(&mut self, line: &str) {
        let Some(ref mut f) = self.out else {
            return;
        };
        let clean = line.replace('\n', " ");
        if writeln!(f, "{clean}").is_err() || f.flush().is_err() {
            self.out = None;
        }
    }

    pub fn announce(&mut self, wid: u32, app: &str) {
        let payload = json!({
            "proto": EMBED_PROTO,
            "wid": wid,
            "pid": std::process::id(),
            "app": app,
            "pane": true,
            "tree": true,
            "toolbar": true,
        });
        self.send(&format!("EMBED {payload}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_embed_args() {
        let args: Vec<String> = vec![
            "--embed-into".into(),
            "0x1234".into(),
            "--embed-top=5678".into(),
            "--select".into(),
            "cups".into(),
        ];
        let (spec, rest) = parse_embed_args(&args).unwrap();
        assert_eq!(
            spec,
            Some(EmbedSpec {
                slot: 0x1234,
                top: 5678
            })
        );
        assert_eq!(rest, vec!["--select", "cups"]);
    }

    #[test]
    fn test_parse_embed_bad_xid() {
        let args = vec!["--embed-into".into(), "0".into()];
        assert!(parse_embed_args(&args).is_err());
    }
}
