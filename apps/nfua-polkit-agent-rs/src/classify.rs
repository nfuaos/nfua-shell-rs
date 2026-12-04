//! Action classification, identity resolution, and detail formatting for PolicyKit prompts.
//!
//! Direct 1:1 port of `nfua_polkit_agent/classify.py`.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::path::Path;

pub const DESTRUCTIVE_KEYWORDS: &[&str] = &[
    "udisks2.modify-device",
    "udisks2.filesystem",
    "udisks2.format",
    "udisks2.partition",
    "udisks2.encrypted",
    "udisks2.ata-",
    "udisks2.nvme-",
    "diskmgmt",
    "nfuaos.diskmgmt",
    "nfuaos.restore",
    "nfuaos.devmgr",
    "nfuaos.sysprop",
    "gparted",
    "parted",
    "mkfs",
    "format",
    "partition",
    "wipe",
    "erase",
    "shred",
    "grub",
    "bootloader",
    "luks",
    "cryptsetup",
    "lvresize",
    "lvremove",
    "vgremove",
    "pvremove",
    "uninstall",
    "purge",
];

pub const DESTRUCTIVE_DETAIL_KEYS: &[&str] = &["drive", "device", "block_device", "partition"];

pub const REQUESTER_PID_KEYS: &[&str] = &[
    "polkit.subject-pid",
    "polkit.requester-pid",
    "requester-pid",
    "requester_pid",
    "polkit.caller-pid",
    "pid",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequesterInfo {
    pub pid: Option<u32>,
    pub exe: String,
    pub comm: String,
    pub program: String,
    pub command_line: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawIdentity {
    UnixUser(u32),
    UnixGroup(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIdentity {
    pub kind: &'static str,
    pub id: u32,
    pub username: String,
    pub display: String,
    pub is_current: bool,
}

fn split_cmdline(cmdline: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut has_token = false;

    for ch in cmdline.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                escape = true;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                escape = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_whitespace() => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if in_single || in_double || escape {
        // Fallback to simple whitespace split on malformed quoting (mirrors Python shlex fallback)
        return cmdline.split_whitespace().map(ToString::to_string).collect();
    }
    if has_token {
        out.push(cur);
    }
    out
}

fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}

/// Return the first non-`env` executable token from a `pkexec env ...` command line.
pub fn unwrap_env_command(cmdline: &str) -> String {
    let tokens = split_cmdline(cmdline);
    if tokens.is_empty() {
        return String::new();
    }
    let mut idx = 0usize;
    if basename(&tokens[0]) == "env" {
        idx = 1;
    }
    let mut skip_next = false;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        idx += 1;
        if skip_next {
            skip_next = false;
            continue;
        }
        if tok == "--" {
            return tokens.get(idx).cloned().unwrap_or_default();
        }
        if matches!(
            tok.as_str(),
            "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string"
        ) {
            skip_next = true;
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        if tok.contains('=') && !tok.starts_with('/') {
            continue;
        }
        return tok.clone();
    }
    tokens[0].clone()
}

/// Resolve requester PID, `/proc/<pid>/exe` path, and command metadata from Polkit details.
pub fn resolve_requester(details: &HashMap<String, String>, proc_root: &Path) -> RequesterInfo {
    let mut pid: Option<u32> = None;
    for key in REQUESTER_PID_KEYS {
        if let Some(raw) = details.get(*key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = trimmed.parse::<u32>() {
                    if n > 0 {
                        pid = Some(n);
                        break;
                    }
                }
            }
        }
    }

    let mut exe = String::new();
    let mut comm = String::new();
    if let Some(p) = pid {
        let pdir = proc_root.join(p.to_string());
        if let Ok(target) = fs::read_link(pdir.join("exe")) {
            exe = target.to_string_lossy().into_owned();
        }
        if let Ok(raw) = fs::read(pdir.join("comm")) {
            comm = String::from_utf8_lossy(&raw).trim().to_string();
        }
    }

    RequesterInfo {
        pid,
        exe,
        comm,
        program: details
            .get("program")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        command_line: details
            .get("command-line")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

/// Return `true` when the Polkit request represents a destructive or disk-write action.
pub fn is_destructive(action_id: &str, message: &str, details: &HashMap<String, String>) -> bool {
    let aid = action_id.to_ascii_lowercase();
    let polkit_msg = details
        .get("polkit.message")
        .map(String::as_str)
        .unwrap_or("");
    let msg = format!("{message} {polkit_msg}").to_ascii_lowercase();

    if DESTRUCTIVE_KEYWORDS.iter().any(|tok| aid.contains(tok)) {
        return true;
    }
    const MSG_WORDS: &[&str] = &[
        "format ",
        "erase ",
        "wipe ",
        "partition",
        "delete all",
        "destroy",
        "reclaim",
    ];
    if MSG_WORDS.iter().any(|w| msg.contains(w)) {
        return true;
    }
    const WRITE_VERBS: &[&str] = &["modify", "write", "format", "delete", "resize", "mount-system"];
    for (k, v) in details {
        let kl = k.to_ascii_lowercase();
        let vl = v.to_ascii_lowercase();
        if DESTRUCTIVE_DETAIL_KEYS.contains(&kl.as_str())
            && (vl.contains("/dev/") || vl.contains("format") || vl.contains("wipe"))
            && WRITE_VERBS.iter().any(|w| aid.contains(w) || msg.contains(w))
        {
            return true;
        }
    }
    false
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut new_word = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            out.push(ch);
            new_word = true;
        } else if new_word {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
            new_word = false;
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// Title of the shell app an action of ours belongs to. Only the action ID counts: it is registered
/// by root, while a requester can put any text into the details.
pub fn shell_app_title(action_id: &str) -> Option<&'static str> {
    let part = action_id.trim().strip_prefix("io.github.nfuaos.")?.split('.').next()?;
    Some(match part {
        "accounts" => "User Accounts",
        "cleanup" => "Disk Cleanup",
        "devmgr" => "Device Manager",
        "diskmgmt" => "Disk Management",
        "firewall" => "Firewall",
        "games" => "Games",
        "gpu" => "Graphics Settings",
        "install" => "App Installer",
        "locale" => "Language Settings",
        "restore" => "System Restore",
        "settings" => "Settings",
        "sharing" => "Folder Sharing",
        "sysprop" => "System Properties",
        _ => return None,
    })
}

/// Derive a clean human-readable application/component name from Polkit metadata.
pub fn friendly_app_name(action_id: &str, details: &HashMap<String, String>) -> String {
    if let Some(title) = shell_app_title(action_id) {
        return title.to_string();
    }
    let cmdline = details
        .get("command-line")
        .map(|s| s.trim())
        .unwrap_or("");
    let prog = details.get("program").map(|s| s.trim()).unwrap_or("");
    if !prog.is_empty() {
        let base = basename(prog);
        if base == "env" && !cmdline.is_empty() {
            let unwrapped = unwrap_env_command(cmdline);
            if !unwrapped.is_empty() {
                return basename(&unwrapped).to_string();
            }
        }
        return base.to_string();
    }
    for key in ["polkit.app_name", "command-line", "unit", "service"] {
        if let Some(val) = details.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if key == "command-line" {
                let cmd = unwrap_env_command(val);
                if !cmd.is_empty() {
                    return basename(&cmd).to_string();
                }
                return val.split_whitespace().next().unwrap_or(val).to_string();
            }
            return val.to_string();
        }
    }
    let aid = action_id.trim();
    if aid.is_empty() {
        return "System Action".to_string();
    }
    let parts: Vec<&str> = aid.split('.').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        if matches!(parts[0], "io" | "org" | "com" | "net") && parts.len() >= 3 {
            let domain_app = parts[2];
            if domain_app == "nfuaos" && parts.len() >= 4 {
                let cleaned = parts[3].replace(['-', '_'], " ");
                return format!("NFUA {}", title_case(&cleaned));
            }
            let cleaned = domain_app.replace(['-', '_'], " ");
            return title_case(&cleaned);
        }
        let cleaned = parts[parts.len() - 2].replace(['-', '_'], " ");
        return title_case(&cleaned);
    }
    aid.to_string()
}

/// Safe `getpwuid_r` wrapper returning `(username, gecos_full_name)`.
pub fn lookup_user(uid: u32) -> Option<(String, String)> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `getpwuid_r` writes into our stack `passwd` and heap `buf`.
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    // SAFETY: `result` is non-null and initialized by `getpwuid_r`.
    let pw = unsafe { &*result };
    let name = if pw.pw_name.is_null() {
        uid.to_string()
    } else {
        // SAFETY: `pw_name` is a valid NUL-terminated C string inside `buf`.
        unsafe { CStr::from_ptr(pw.pw_name) }
            .to_string_lossy()
            .into_owned()
    };
    let gecos = if pw.pw_gecos.is_null() {
        String::new()
    } else {
        // SAFETY: `pw_gecos` is a valid NUL-terminated C string inside `buf`.
        unsafe { CStr::from_ptr(pw.pw_gecos) }
            .to_string_lossy()
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Some((name, gecos))
}

/// `getgrgid_r` wrapper returning `(group_name, member_user_names)`. Retries with a bigger
/// buffer on `ERANGE` (large groups), up to 1 MiB.
fn lookup_group(gid: u32) -> Option<(String, Vec<String>)> {
    let mut size = 4096usize;
    loop {
        let mut grp = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut buf = vec![0u8; size];
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `getgrgid_r` writes into our stack `group` and heap `buf`.
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                grp.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && size < (1 << 20) {
            size *= 4;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY: `result` is non-null and initialized by `getgrgid_r`.
        let g = unsafe { &*result };
        if g.gr_name.is_null() {
            return None;
        }
        // SAFETY: `gr_name` is a valid NUL-terminated C string inside `buf`.
        let name = unsafe { CStr::from_ptr(g.gr_name) }.to_string_lossy().into_owned();
        let mut members = Vec::new();
        if !g.gr_mem.is_null() {
            for i in 0..4096usize {
                // SAFETY: `gr_mem` is a NULL-terminated array of C strings inside `buf`.
                let p = unsafe { *g.gr_mem.add(i) };
                if p.is_null() {
                    break;
                }
                // SAFETY: Each entry is a valid NUL-terminated C string inside `buf`.
                members.push(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned());
            }
        }
        return Some((name, members));
    }
}

/// `getpwnam_r` wrapper: uid of the account `name`.
fn lookup_uid_by_name(name: &str) -> Option<u32> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `getpwnam_r` with a NUL-terminated name, our stack `passwd` and heap `buf`.
    let rc = unsafe {
        libc::getpwnam_r(
            cname.as_ptr(),
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    // SAFETY: `result` is non-null and initialized by `getpwnam_r`.
    Some(unsafe { (*result).pw_uid })
}

/// Expand polkit identities into the unix users that can actually authenticate. A
/// `unix-group` identity becomes its member accounts (what polkitd itself and other agents do):
/// the helper only takes a user name, so passing a group name would try to authenticate an
/// account that does not exist or, worse, an unrelated account with the same name.
pub fn expand_identities(
    raw: &[RawIdentity],
    group_members: impl Fn(u32) -> Vec<String>,
    uid_of: impl Fn(&str) -> Option<u32>,
) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for ident in raw {
        match *ident {
            RawIdentity::UnixUser(uid) => {
                if !out.contains(&uid) {
                    out.push(uid);
                }
            }
            RawIdentity::UnixGroup(gid) => {
                for name in group_members(gid).iter().take(256) {
                    if let Some(uid) = uid_of(name) {
                        if !out.contains(&uid) {
                            out.push(uid);
                        }
                    }
                }
            }
        }
        if out.len() >= 256 {
            break;
        }
    }
    out
}

pub fn current_uid() -> u32 {
    // SAFETY: `getuid()` is always safe to call.
    unsafe { libc::getuid() }
}

/// Convert raw Polkit identities into sorted display records, preferring the active user first.
pub fn resolve_identities(raw: &[RawIdentity]) -> Vec<ResolvedIdentity> {
    let cur_uid = current_uid();
    let mut items = Vec::new();
    let uids = expand_identities(
        raw,
        |gid| lookup_group(gid).map(|(_, m)| m).unwrap_or_default(),
        lookup_uid_by_name,
    );

    for uid in uids {
        let (username, gecos) =
            lookup_user(uid).unwrap_or_else(|| (uid.to_string(), String::new()));
        let display = if !gecos.is_empty() && gecos != username {
            format!("{gecos} ({username})")
        } else {
            username.clone()
        };
        items.push(ResolvedIdentity {
            kind: "unix-user",
            id: uid,
            username,
            display,
            is_current: uid == cur_uid,
        });
    }

    if items.is_empty() {
        let (username, gecos) =
            lookup_user(cur_uid).unwrap_or_else(|| (cur_uid.to_string(), String::new()));
        let display = if !gecos.is_empty() && gecos != username {
            format!("{gecos} ({username})")
        } else {
            username.clone()
        };
        items.push(ResolvedIdentity {
            kind: "unix-user",
            id: cur_uid,
            username,
            display,
            is_current: true,
        });
    }

    items.sort_by_key(|x| !x.is_current);
    items
}

/// Return clean `(label, value)` rows for the expandable Details section.
pub fn format_details(
    action_id: &str,
    details: &HashMap<String, String>,
    requester: &RequesterInfo,
) -> Vec<(String, String)> {
    let mut rows = vec![(
        "Action ID".to_string(),
        if action_id.is_empty() {
            "—".to_string()
        } else {
            action_id.to_string()
        },
    )];

    if !requester.exe.is_empty() {
        let val = match requester.pid {
            Some(pid) => format!("{} (PID {pid})", requester.exe),
            None => requester.exe.clone(),
        };
        rows.push(("Requester".to_string(), val));
    } else if !requester.comm.is_empty() {
        if let Some(pid) = requester.pid {
            rows.push(("Requester".to_string(), format!("{} (PID {pid})", requester.comm)));
        }
    }

    let mut keys: Vec<&String> = details.keys().collect();
    keys.sort();
    for k in keys {
        let v = details.get(k).map(|s| s.trim()).unwrap_or("");
        if v.is_empty() {
            continue;
        }
        let stripped = k
            .replace("polkit.", "")
            .replace(['_', '-'], " ");
        let pretty_k = title_case(stripped.trim());
        rows.push((pretty_k, v.to_string()));
    }
    rows
}

/// Format the requester subtitle line displayed inside the action card (if any).
///
/// The shell's apps reach their helper through a D-Bus command-line tool, whose path says nothing
/// to the user: such a caller is named after the app the action belongs to. Every other program is
/// shown as it is, and the raw path and PID always stay in the details.
pub fn requester_card_line(action_id: &str, req: &RequesterInfo) -> Option<String> {
    let is_bus_tool = matches!(
        req.exe.strip_suffix(" (deleted)").unwrap_or(&req.exe),
        "/usr/bin/gdbus" | "/usr/bin/busctl" | "/usr/bin/dbus-send"
    );
    if let Some(title) = shell_app_title(action_id).filter(|_| is_bus_tool) {
        return Some(format!("Requested by: {title}"));
    }
    let exe_is_multicall = req.exe.ends_with("/nfua-shell-bin")
        || req.exe.ends_with("/nfua-shell-bin (deleted)")
        || req.exe == "nfua-shell-bin";
    if exe_is_multicall && !req.comm.is_empty() {
        if let Some(pid) = req.pid {
            return Some(format!("Requested by: {} (PID {pid})", req.comm));
        }
        return Some(format!("Requested by: {}", req.comm));
    }
    if !req.exe.is_empty() {
        if let Some(pid) = req.pid {
            return Some(format!("Requested by: {} (PID {pid})", req.exe));
        }
        return Some(format!("Requested by: {}", req.exe));
    }
    if !req.comm.is_empty() {
        if let Some(pid) = req.pid {
            return Some(format!("Requested by: {} (PID {pid})", req.comm));
        }
    }
    if let Some(pid) = req.pid {
        return Some(format!("Requested by: PID {pid}"));
    }
    None
}

/// Select the primary action message and optional secondary `polkit.message` line.
pub fn primary_and_secondary_message(
    raw_message: &str,
    details: &HashMap<String, String>,
) -> (String, Option<String>) {
    let raw = raw_message.trim();
    let polkit_msg = details
        .get("polkit.message")
        .map(|s| s.trim())
        .unwrap_or("");
    let primary = if !polkit_msg.is_empty()
        && (raw.is_empty() || raw.to_ascii_lowercase().starts_with("authentication is required"))
    {
        polkit_msg.to_string()
    } else if !raw.is_empty() {
        raw.to_string()
    } else if !polkit_msg.is_empty() {
        polkit_msg.to_string()
    } else {
        "Authentication is required to perform this action.".to_string()
    };
    let secondary = if !polkit_msg.is_empty() && polkit_msg != primary {
        Some(polkit_msg.to_string())
    } else {
        None
    };
    (primary, secondary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_destructive_classification() {
        let empty = HashMap::new();
        assert!(is_destructive("org.freedesktop.udisks2.modify-device", "", &empty));
        assert!(is_destructive("org.freedesktop.udisks2.filesystem-mount-system", "", &empty));
        assert!(is_destructive("io.github.nfuaos.diskmgmt.format", "", &empty));
        assert!(is_destructive("io.github.nfuaos.restore.apply", "", &empty));
        assert!(is_destructive("io.github.nfuaos.devmgr.disable", "", &empty));
        assert!(is_destructive("io.github.nfuaos.sysprop.grub-update", "", &empty));
        assert!(!is_destructive(
            "org.freedesktop.packagekit.package-install",
            "Install software",
            &empty
        ));
        assert!(!is_destructive(
            "io.github.nfuaos.firewall.enable",
            "Turn on firewall",
            &empty
        ));

        let mut det = HashMap::new();
        det.insert("polkit.message".into(), "Wipe disk /dev/sdb".into());
        assert!(is_destructive("io.github.nfuaos.helper.run", "", &det));
    }

    #[test]
    fn test_friendly_app_name_and_env_unwrap() {
        let empty = HashMap::new();
        assert_eq!(
            friendly_app_name("io.github.nfuaos.diskmgmt.format", &empty),
            "Disk Management"
        );
        assert_eq!(friendly_app_name("io.github.nfuaos.install.run", &empty), "App Installer");
        // A new component without a title still gets a readable name.
        assert_eq!(friendly_app_name("io.github.nfuaos.new-part.run", &empty), "NFUA New Part");
        let mut fake = HashMap::new();
        fake.insert("polkit.app_name".into(), "Something else".into());
        assert_eq!(friendly_app_name("io.github.nfuaos.install.run", &fake), "App Installer");
        let mut det = HashMap::new();
        det.insert("program".into(), "/usr/bin/nfua-settings".into());
        assert_eq!(friendly_app_name("org.example.tool.run", &det), "nfua-settings");

        let mut env_det = HashMap::new();
        env_det.insert("program".into(), "/usr/bin/env".into());
        env_det.insert(
            "command-line".into(),
            "/usr/bin/env FOO=bar -u BAZ /tmp/custom-tool --flag".into(),
        );
        assert_eq!(
            friendly_app_name("org.freedesktop.policykit.exec", &env_det),
            "custom-tool"
        );
    }

    #[test]
    fn test_requester_line_names_the_app_behind_a_bus_tool() {
        let req = |exe: &str| RequesterInfo {
            pid: Some(4242),
            exe: exe.into(),
            comm: "x".into(),
            ..Default::default()
        };
        let line = |action: &str, exe: &str| requester_card_line(action, &req(exe)).unwrap();
        let install = "io.github.nfuaos.install.run";
        assert_eq!(line(install, "/usr/bin/gdbus"), "Requested by: App Installer");
        assert_eq!(line(install, "/usr/bin/gdbus (deleted)"), "Requested by: App Installer");
        // Nothing else may hide behind the title.
        assert_eq!(line(install, "/tmp/gdbus"), "Requested by: /tmp/gdbus (PID 4242)");
        assert_eq!(
            line("org.freedesktop.systemd1.manage-units", "/usr/bin/gdbus"),
            "Requested by: /usr/bin/gdbus (PID 4242)"
        );
        let rows = format_details(install, &HashMap::new(), &req("/usr/bin/gdbus"));
        assert!(rows.contains(&("Requester".into(), "/usr/bin/gdbus (PID 4242)".into())));
    }

    #[test]
    fn test_resolve_requester_and_bad_pids() {
        let mut det = HashMap::new();
        det.insert("polkit.subject-pid".into(), std::process::id().to_string());
        det.insert("command-line".into(), "/usr/bin/env /bin/true".into());
        let r = resolve_requester(&det, Path::new("/proc"));
        assert_eq!(r.pid, Some(std::process::id()));
        assert!(!r.exe.is_empty());
        assert_eq!(r.command_line, "/usr/bin/env /bin/true");

        for bad in ["²", "١٢٣", "-5", "0", "abc"] {
            let mut bd = HashMap::new();
            bd.insert("polkit.subject-pid".into(), bad.into());
            let br = resolve_requester(&bd, Path::new("/proc"));
            assert_eq!(br.pid, None);
            assert!(br.exe.is_empty());
        }
    }

    #[test]
    fn test_resolve_identities_ordering() {
        let cur = current_uid();
        let list = resolve_identities(&[
            RawIdentity::UnixUser(0),
            RawIdentity::UnixUser(cur),
            RawIdentity::UnixUser(cur), // duplicate
        ]);
        assert_eq!(list.len(), if cur == 0 { 1 } else { 2 });
        assert_eq!(list[0].id, cur);
        assert!(list[0].is_current);
        if cur != 0 {
            assert_eq!(list[1].username, "root");
        }
    }

    #[test]
    fn test_format_details() {
        let mut det = HashMap::new();
        det.insert("device".into(), "/dev/nvme0n1p3".into());
        det.insert("polkit.caller".into(), "app".into());
        let req = RequesterInfo::default();
        let rows = format_details("io.github.nfuaos.diskmgmt.format", &det, &req);
        assert_eq!(
            rows[0],
            ("Action ID".to_string(), "io.github.nfuaos.diskmgmt.format".to_string())
        );
        assert!(rows.contains(&("Device".to_string(), "/dev/nvme0n1p3".to_string())));
        assert!(rows.contains(&("Caller".to_string(), "app".to_string())));
    }

    #[test]
    fn test_group_identities_expand_to_member_users_never_group_names() {
        let members = |gid: u32| -> Vec<String> {
            match gid {
                27 => vec!["alice".into(), "bob".into(), "ghost".into()],
                _ => Vec::new(),
            }
        };
        let uid_of = |name: &str| -> Option<u32> {
            match name {
                "alice" => Some(1000),
                "bob" => Some(1001),
                _ => None,
            }
        };
        let raw = [
            RawIdentity::UnixUser(1001),
            RawIdentity::UnixGroup(27),
            RawIdentity::UnixGroup(9999),
            RawIdentity::UnixUser(1001),
        ];
        // bob first (direct), alice from the group, the unknown member and empty group dropped.
        assert_eq!(expand_identities(&raw, members, uid_of), vec![1001, 1000]);
        assert!(expand_identities(&[RawIdentity::UnixGroup(9999)], members, uid_of).is_empty());
    }

    #[test]
    fn test_resolve_identities_never_yields_group_entries() {
        // gid 0 normally has no listed members: the result falls back to the current user and
        // never offers a group name as an account to authenticate.
        let ids = resolve_identities(&[RawIdentity::UnixGroup(0)]);
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|i| i.kind == "unix-user"));
    }
}
