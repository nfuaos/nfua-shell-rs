//! `Ctrl+Enter`: run the resolved command with administrator rights through `pkexec`.
//!
//! Pure argv building (unit-tested) plus the policy of what may be elevated: programs, commands,
//! `.desktop` launchers, aliases and shell lines only. URLs, folders, files, Settings pages and
//! the power box are opened by the desktop as the user, never as root. An automated session
//! (agent-session env, `NFUA_AUTOMATION`, ...) never elevates for real; `--dry-run` only records the argv.

use crate::resolver::ResolveResult;

/// Kinds that may run elevated.
const ELEVATABLE: &[&str] = &["program", "command", "path", "launcher", "alias", "shell"];

/// Wrappers that already ask for rights (nothing to add).
const ALREADY_ELEVATED: &[&str] = &["pkexec", "sudo", "doas", "run0"];

pub const AUTOMATION_REFUSAL: &str =
    "Running as administrator is turned off in an automated session (use --dry-run).";

/// Build the `pkexec` argv for `argv`. `pkexec` clears the environment, so a graphical program
/// gets `DISPLAY` / `XAUTHORITY` back through `env`.
pub fn elevated_argv(argv: &[String], display: Option<&str>, xauthority: Option<&str>) -> Vec<String> {
    if argv.is_empty() {
        return Vec::new();
    }
    let prog = argv[0].rsplit('/').next().unwrap_or(&argv[0]);
    if ALREADY_ELEVATED.contains(&prog) {
        return argv.to_vec();
    }
    let mut out = vec!["pkexec".to_string()];
    let vars: Vec<String> = [("DISPLAY", display), ("XAUTHORITY", xauthority)]
        .iter()
        .filter_map(|(k, v)| v.filter(|s| !s.is_empty()).map(|s| format!("{k}={s}")))
        .collect();
    if !vars.is_empty() {
        out.push("env".into());
        out.extend(vars);
    }
    out.extend(argv.iter().cloned());
    out
}

/// Turn a resolved result into its elevated form, or explain why it cannot be elevated.
pub fn elevate(
    res: &ResolveResult,
    display: Option<&str>,
    xauthority: Option<&str>,
    in_automation: bool,
    dry_run: bool,
) -> Result<ResolveResult, String> {
    if !ELEVATABLE.contains(&res.kind.as_str()) {
        return Err(format!(
            "'{}' opens as a {}, which cannot be run as administrator.",
            res.text.trim(),
            res.kind
        ));
    }
    if in_automation && !dry_run {
        return Err(AUTOMATION_REFUSAL.into());
    }
    let mut out = res.clone();
    out.argv = elevated_argv(&res.argv, display, xauthority);
    out.extra.insert("elevated".into(), serde_json::Value::Bool(true));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn res(kind: &str, argv: &[&str]) -> ResolveResult {
        ResolveResult {
            ok: true,
            kind: kind.into(),
            text: argv.join(" "),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: String::new(),
            terminal: false,
            title: String::new(),
            message: String::new(),
            extra: Map::new(),
        }
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn wraps_with_pkexec_and_display_env() {
        assert_eq!(
            elevated_argv(&v(&["editor", "/etc/hosts"]), Some(":0"), Some("/tmp/xa")),
            v(&["pkexec", "env", "DISPLAY=:0", "XAUTHORITY=/tmp/xa", "editor", "/etc/hosts"])
        );
        assert_eq!(elevated_argv(&v(&["top"]), None, Some("")), v(&["pkexec", "top"]));
        assert!(elevated_argv(&[], Some(":0"), None).is_empty());
    }

    #[test]
    fn never_double_wraps() {
        let a = v(&["/usr/bin/pkexec", "tool"]);
        assert_eq!(elevated_argv(&a, Some(":0"), None), a);
        let s = v(&["sudo", "tool"]);
        assert_eq!(elevated_argv(&s, None, None), s);
    }

    #[test]
    fn only_program_like_kinds_elevate() {
        for k in ["program", "command", "path", "launcher", "alias", "shell"] {
            let r = elevate(&res(k, &["tool"]), Some(":0"), None, false, false).unwrap();
            assert_eq!(r.argv[0], "pkexec");
            assert_eq!(r.extra.get("elevated"), Some(&serde_json::Value::Bool(true)));
        }
        for k in ["url", "folder", "file", "settings", "power"] {
            assert!(elevate(&res(k, &["xdg-open", "x"]), None, None, false, false).is_err());
        }
    }

    #[test]
    fn automation_refuses_unless_dry_run() {
        let r = res("program", &["tool"]);
        assert_eq!(elevate(&r, None, None, true, false).unwrap_err(), AUTOMATION_REFUSAL);
        assert_eq!(elevate(&r, None, None, true, true).unwrap().argv, v(&["pkexec", "tool"]));
    }
}
