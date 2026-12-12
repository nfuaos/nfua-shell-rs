//! Applies own key -> key remaps to the X server via `setxkbmap -print` + `xkbcomp`,
//! preserving all existing XKB options (`caps:menu`, `compose:menu`, ...).
//! 1:1 port of `nfua_keybinder/xkbapply.py`.

use crate::{names, store, xkb};
use std::collections::BTreeMap;
use std::env;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub const PROGRAM: &str = "nfua-keybinder";

/// How long one `setxkbmap` / `xkbcomp` run may take. Both finish in well under a second; a
/// wedged X server must not hang the window, the sign-in step or a keyboard plug-in.
pub const CMD_TIMEOUT: Duration = Duration::from_secs(10);

/// Run `prog` with piped output and [`CMD_TIMEOUT`]; killed when it overruns.
pub fn run_cmd(prog: &str, args: &[String], stdin_text: Option<&str>) -> Result<std::process::Output, String> {
    run_cmd_within(prog, args, stdin_text, CMD_TIMEOUT)
}

pub(crate) fn run_cmd_within(
    prog: &str,
    args: &[String],
    stdin_text: Option<&str>,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_text.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{prog} failed: {e}"))?;
    // A pidfd names this very process even after it is reaped, so the kill on timeout can never
    // reach a recycled pid.
    // SAFETY: plain syscall with a pid we own and no flags.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;
    let pidfd = (pidfd >= 0).then(|| {
        // SAFETY: `pidfd_open` returned a fresh descriptor that nothing else owns.
        unsafe { OwnedFd::from_raw_fd(pidfd) }
    });
    // Feed stdin from a helper thread: a keymap is larger than a pipe buffer, and a child
    // that fills its stdout/stderr pipe before reading all of stdin would deadlock us.
    let feeder = match (stdin_text, child.stdin.take()) {
        (Some(input), Some(mut st)) => {
            let data = input.as_bytes().to_vec();
            Some(std::thread::spawn(move || {
                let _ = st.write_all(&data);
            }))
        }
        _ => None,
    };
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(timeout) {
        Ok(r) => r.map_err(|e| format!("{prog} failed: {e}")),
        Err(_) => {
            if let Some(fd) = &pidfd {
                // SAFETY: `fd` is a valid pidfd; SIGKILL needs no siginfo.
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd(),
                        libc::SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0u32,
                    );
                }
            }
            // The killed child closes its pipes, so the waiter returns and reaps it.
            let _ = rx.recv_timeout(Duration::from_secs(2));
            Err(format!("{prog} did not finish within {} s", timeout.as_secs()))
        }
    };
    if out.is_ok() {
        let _ = waiter.join();
    }
    if let Some(t) = feeder {
        if out.is_ok() {
            let _ = t.join();
        }
    }
    out
}

pub fn names_args(spec: &xkb::Spec) -> Vec<String> {
    let mut a = vec![
        "-rules".into(),
        spec.rules.clone(),
        "-model".into(),
        spec.model.clone(),
        "-layout".into(),
        spec.layout.clone(),
    ];
    if !spec.variant.is_empty() {
        a.push("-variant".into());
        a.push(spec.variant.clone());
    }
    a.push("-option".into());
    a.push(String::new());
    for o in spec.option_list() {
        a.push("-option".into());
        a.push(o);
    }
    a
}

pub fn current_spec(display: &str) -> Result<xkb::Spec, String> {
    let out = run_cmd(
        "setxkbmap",
        &["-display".into(), display.into(), "-query".into()],
        None,
    )?;
    if !out.status.success() {
        return Err(format!("cannot read the keyboard map of display {display:?}"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.contains("layout") {
        return Err(format!("cannot read the keyboard map of display {display:?}"));
    }
    let mut s = xkb::parse_query(&stdout);
    s.origin = "display".into();
    Ok(s)
}

pub fn with_remaps(description: &str, groups: usize) -> Result<String, String> {
    let mut extra = String::new();
    for g in 1..=groups.max(1) {
        extra.push_str(&format!("+{PROGRAM}(remaps):{g}"));
    }
    let Some(sym_pos) = description.find("xkb_symbols") else {
        return Err("unexpected keymap description (no symbols include)".into());
    };
    let tail = &description[sym_pos..];
    let Some(inc_rel) = tail.find("include") else {
        return Err("unexpected keymap description (no symbols include)".into());
    };
    let after_inc = sym_pos + inc_rel + "include".len();
    let Some(q1_rel) = description[after_inc..].find('"') else {
        return Err("unexpected keymap description (no symbols include)".into());
    };
    let q1 = after_inc + q1_rel;
    let Some(q2_rel) = description[q1 + 1..].find('"') else {
        return Err("unexpected keymap description (no symbols include)".into());
    };
    let q2 = q1 + 1 + q2_rel;
    let mut out = String::with_capacity(description.len() + extra.len());
    out.push_str(&description[..q2]);
    out.push_str(&extra);
    out.push_str(&description[q2..]);
    Ok(out)
}

pub fn apply(display: Option<&str>, remaps: Option<&BTreeMap<String, String>>) -> Result<xkb::Spec, String> {
    let disp = display
        .map(String::from)
        .or_else(|| env::var("DISPLAY").ok().filter(|s| !s.is_empty()))
        .ok_or_else(|| "no X display".to_string())?;
    let owned_remaps;
    let rem = match remaps {
        Some(r) => r,
        None => {
            owned_remaps = store::read_remaps();
            &owned_remaps
        }
    };
    let spec = current_spec(&disp)?;
    if rem.is_empty() {
        let mut args = vec!["-display".into(), disp];
        args.extend(names_args(&spec));
        let out = run_cmd("setxkbmap", &args, None)?;
        if !out.status.success() {
            return Err(format!(
                "setxkbmap: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        return Ok(spec);
    }
    store::write_remaps(rem)?;
    let mut args = vec!["-display".into(), disp.clone()];
    args.extend(names_args(&spec));
    args.push("-print".into());
    let out = run_cmd("setxkbmap", &args, None)?;
    if !out.status.success() {
        return Err(format!(
            "setxkbmap -print: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let desc = with_remaps(&String::from_utf8_lossy(&out.stdout), spec.layouts().len())?;
    let exe = names::which_bin("xkbcomp").ok_or_else(|| "xkbcomp is not installed".to_string())?;
    let inc_flag = format!("-I{}", store::symbols_dir().display());
    let xc_out = run_cmd(
        &exe.to_string_lossy(),
        &["-w".into(), "0".into(), inc_flag, "-".into(), disp],
        Some(&desc),
    )?;
    if !xc_out.status.success() {
        let err = String::from_utf8_lossy(&xc_out.stderr).trim().to_string();
        let out_s = String::from_utf8_lossy(&xc_out.stdout).trim().to_string();
        return Err(format!("xkbcomp: {}", if err.is_empty() { out_s } else { err }));
    }
    Ok(spec)
}

pub fn live_symbols(display: &str) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    let Ok(r) = run_cmd("xkbcomp", &["-xkb".into(), display.into(), "-".into()], None) else {
        return out;
    };
    if !r.status.success() {
        return out;
    }
    let text = String::from_utf8_lossy(&r.stdout);
    let mut pos = 0usize;
    while let Some(idx) = text[pos..].find("key ") {
        let start = pos + idx + 4;
        pos = start;
        let rest = &text[start..];
        let trimmed = rest.trim_start();
        if !trimmed.starts_with('<') {
            continue;
        }
        let Some(end_angle) = trimmed.find('>') else {
            continue;
        };
        let key_name = &trimmed[1..end_angle];
        if key_name.is_empty()
            || !key_name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '+' || c == '-')
        {
            continue;
        }
        let after_angle = &trimmed[end_angle + 1..];
        let Some(brace_open) = after_angle.find('{') else {
            continue;
        };
        let Some(brace_close) = after_angle[brace_open..].find("};") else {
            continue;
        };
        let body = &after_angle[brace_open + 1..brace_open + brace_close];
        let list_str = if let Some(g1) = body.find("symbols[Group1]") {
            body[g1..].find('[').and_then(|o| {
                let s = &body[g1 + o + 1..];
                s.find(']').map(|c| &s[..c])
            })
        } else {
            body.find('[').and_then(|o| {
                let s = &body[o + 1..];
                s.find(']').map(|c| &s[..c])
            })
        };
        if let Some(ls) = list_str {
            let syms: Vec<String> = ls
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !syms.is_empty() {
                out.insert(key_name.to_string(), syms);
            }
        }
    }
    out
}

pub fn remaps_live(display: &str, remaps: Option<&BTreeMap<String, String>>) -> Vec<(String, String, Option<Vec<String>>)> {
    let owned;
    let rem = match remaps {
        Some(r) => r,
        None => {
            owned = store::read_remaps();
            &owned
        }
    };
    let live = live_symbols(display);
    let mut missing = Vec::new();
    for (k, v) in rem {
        let cur = live.get(k);
        if cur.and_then(|list| list.first()).map(String::as_str) != Some(v.as_str()) {
            missing.push((k.clone(), v.clone(), cur.cloned()));
        }
    }
    missing
}
