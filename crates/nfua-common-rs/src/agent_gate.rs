//! Agent-session detection without vendor names in shipped binaries.
//!
//! NFUA admin apps turn read-only (and helpers refuse real mutations) when they run inside an
//! automated coding-agent session. Those sessions are recognised by a handful of well-known
//! environment-variable prefixes. Matching them by name would compile the vendor names into every
//! ELF, so the prefixes are stored only as `(length, FNV-1a 64)` pairs: a key matches when the
//! hash of its first `length` bytes equals the stored hash. The protection is identical; `strings`
//! on a release binary finds nothing.
//!
//! Neutral switches that need no hashing:
//! - [`READONLY_VAR`] (`NFUA_AGENT_READONLY`), non-empty and not `0`: agent session.
//! - `NFUA_AUTOMATION`, non-empty and not `0`: agent session (older name, still honoured).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

/// Neutral marker the local agent wrappers export.
pub const READONLY_VAR: &str = "NFUA_AGENT_READONLY";
/// Older neutral marker, still honoured.
pub const LEGACY_VAR: &str = "NFUA_AUTOMATION";

/// FNV-1a 64-bit hash (offset basis `0xcbf29ce484222325`, prime `0x100000001b3`).
pub const fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h
}

/// `(prefix length, FNV-1a 64 of the prefix)` for the agent-session env prefixes.
const AGENT_PREFIXES: [(usize, u64); 3] = [
    (6, 0x612c_8139_0b1a_1c37),
    (12, 0x648c_14b3_449a_e466),
    (4, 0x7988_2a8b_96be_1665),
];

/// `(prefix length, FNV-1a 64 of the prefix)` for vendor API-credential env prefixes whose
/// values must never be shown or logged (a superset of [`AGENT_PREFIXES`]).
const SECRET_PREFIXES: [(usize, u64); 7] = [
    (6, 0x612c_8139_0b1a_1c37),
    (12, 0x648c_14b3_449a_e466),
    (4, 0x7988_2a8b_96be_1665),
    (10, 0xb04b_35da_1879_c9e4),
    (10, 0x8879_37ce_7e7b_43d7),
    (13, 0x84ee_dcab_8764_1240),
    (7, 0xf903_081e_17fc_f194),
];

/// `(prefix length, FNV-1a 64 of the prefix)` for bare tool-family prefixes (no separator) that
/// several admin gates matched before; each one covers a whole tool family, including names
/// outside [`AGENT_PREFIXES`] / [`SECRET_PREFIXES`].
const FAMILY_PREFIXES: [(usize, u64); 3] = [
    (11, 0xe74b_96b3_515f_1b5d),
    (3, 0xfa25_a819_a06b_8bd8),
    (5, 0xb21d_1de7_d057_3664),
];

#[inline]
fn matches_any(key: &[u8], set: &[(usize, u64)]) -> bool {
    set.iter().any(|&(n, h)| key.len() >= n && fnv1a64(&key[..n]) == h)
}

/// True when an environment key carries one of the built-in agent-session prefixes
/// (regardless of its value).
#[inline]
pub fn is_agent_env_key(key: &[u8]) -> bool {
    matches_any(key, &AGENT_PREFIXES)
}

/// True when an environment key names a vendor credential or agent variable whose value must
/// be redacted in UIs and logs.
#[inline]
pub fn is_secret_env_key(key: &[u8]) -> bool {
    matches_any(key, &SECRET_PREFIXES)
}

/// True when an environment key starts with a bare tool-family prefix. Broader than
/// [`is_agent_env_key`]; gates that always matched whole families combine the two.
#[inline]
pub fn is_family_env_key(key: &[u8]) -> bool {
    matches_any(key, &FAMILY_PREFIXES)
}

/// True when one `KEY=value` pair marks an agent session: an agent prefix with a non-empty
/// value, or a neutral marker set to anything but empty / `0`.
pub fn is_agent_env_pair(key: &[u8], value: &[u8]) -> bool {
    if value.is_empty() {
        return false;
    }
    if key == READONLY_VAR.as_bytes() || key == LEGACY_VAR.as_bytes() {
        return value != b"0";
    }
    is_agent_env_key(key)
}

/// Like [`is_agent_env_pair`] but also honours extra plain prefixes (from `automation.txt`).
pub fn is_agent_env_pair_with(key: &[u8], value: &[u8], extra_prefixes: &[String]) -> bool {
    is_agent_env_pair(key, value)
        || (!value.is_empty() && extra_prefixes.iter().any(|p| !p.is_empty() && key.starts_with(p.as_bytes())))
}

/// True when a NUL-separated `/proc/<pid>/environ` block belongs to an agent session.
pub fn environ_blob_is_agent(blob: &[u8]) -> bool {
    environ_blob_is_agent_with(blob, &[])
}

/// [`environ_blob_is_agent`] plus extra plain prefixes.
pub fn environ_blob_is_agent_with(blob: &[u8], extra_prefixes: &[String]) -> bool {
    blob.split(|&b| b == 0).any(|pair| {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            return false;
        };
        is_agent_env_pair_with(&pair[..eq], &pair[eq + 1..], extra_prefixes)
    })
}

/// True when any pair of an environment iterator marks an agent session.
pub fn vars_are_agent<I, K, V>(vars: I) -> bool
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    vars.into_iter()
        .any(|(k, v)| is_agent_env_pair(k.as_ref().as_bytes(), v.as_ref().as_bytes()))
}

/// True when the current process runs inside an agent session.
pub fn current_env_is_agent() -> bool {
    vars_are_agent(std::env::vars_os())
}

/// Keys of the current environment that carry an agent prefix (to strip from child processes).
pub fn agent_env_keys() -> Vec<std::ffi::OsString> {
    std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| is_agent_env_key(k.as_bytes()))
        .collect()
}

/// Remove every agent-prefixed variable from a child command's environment.
pub fn scrub_command(cmd: &mut std::process::Command) {
    for k in agent_env_keys() {
        cmd.env_remove(k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The only place the real prefixes appear: proves the stored hashes match them.
    #[test]
    fn stored_hashes_match_the_prefixes() {
        assert_eq!(AGENT_PREFIXES[0], (6, fnv1a64(b"CLAUDE")));
        assert_eq!(AGENT_PREFIXES[1], (12, fnv1a64(b"ANTIGRAVITY_")));
        assert_eq!(AGENT_PREFIXES[2], (4, fnv1a64(b"AGY_")));
        assert_eq!(SECRET_PREFIXES[3], (10, fnv1a64(b"ANTHROPIC_")));
        assert_eq!(SECRET_PREFIXES[4], (10, fnv1a64(b"GEMINI_CLI")));
        assert_eq!(SECRET_PREFIXES[5], (13, fnv1a64(b"CODEX_SANDBOX")));
        assert_eq!(SECRET_PREFIXES[6], (7, fnv1a64(b"OPENAI_")));
        for (i, p) in AGENT_PREFIXES.iter().enumerate() {
            assert_eq!(SECRET_PREFIXES[i], *p);
        }
        assert_eq!(FAMILY_PREFIXES[0], (11, fnv1a64(b"ANTIGRAVITY")));
        assert_eq!(FAMILY_PREFIXES[1], (3, fnv1a64(b"AGY")));
        assert_eq!(FAMILY_PREFIXES[2], (5, fnv1a64(b"CODEX")));
    }

    #[test]
    fn family_prefixes_cover_the_tool_families() {
        assert!(is_family_env_key(b"ANTIGRAVITY"));
        assert!(is_family_env_key(b"ANTIGRAVITY_AGENT"));
        assert!(is_family_env_key(b"AGY"));
        assert!(is_family_env_key(b"AGY_SESSION"));
        assert!(is_family_env_key(b"CODEX"));
        assert!(is_family_env_key(b"CODEX_HOME"));
        assert!(is_family_env_key(b"CODEX_SANDBOX_NETWORK_DISABLED"));
        assert!(!is_family_env_key(b"CLAUDECODE"));
        assert!(!is_family_env_key(b"ANTIGRAVIT"));
        assert!(!is_family_env_key(b"AG"));
        assert!(!is_family_env_key(b"CODE"));
        assert!(!is_family_env_key(b"XCODEX"));
        assert!(!is_family_env_key(b"codex"));
        assert!(!is_family_env_key(b""));
    }

    #[test]
    fn fnv_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn prefix_matching() {
        assert!(is_agent_env_key(b"CLAUDECODE"));
        assert!(is_agent_env_key(b"CLAUDE_CODE_ENTRYPOINT"));
        assert!(is_agent_env_key(b"CLAUDE"));
        assert!(is_agent_env_key(b"ANTIGRAVITY_AGENT"));
        assert!(is_agent_env_key(b"AGY_SESSION"));
        assert!(!is_agent_env_key(b"CLAUD"));
        assert!(!is_agent_env_key(b"XCLAUDE"));
        assert!(!is_agent_env_key(b"claudecode"));
        assert!(!is_agent_env_key(b"ANTIGRAVITY"));
        assert!(!is_agent_env_key(b"AGY"));
        assert!(!is_agent_env_key(b"ANTHROPIC_API_KEY"));
        assert!(!is_agent_env_key(b"HOME"));
        assert!(!is_agent_env_key(b""));
        assert!(is_secret_env_key(b"ANTHROPIC_API_KEY"));
        assert!(is_secret_env_key(b"OPENAI_API_KEY"));
        assert!(is_secret_env_key(b"GEMINI_CLI_IDE"));
        assert!(is_secret_env_key(b"CODEX_SANDBOX_NETWORK_DISABLED"));
        assert!(is_secret_env_key(b"CLAUDECODE"));
        assert!(!is_secret_env_key(b"GEMINI"));
        assert!(!is_secret_env_key(b"PATH"));
    }

    #[test]
    fn pairs_and_blobs() {
        assert!(is_agent_env_pair(b"CLAUDECODE", b"1"));
        assert!(!is_agent_env_pair(b"CLAUDECODE", b""));
        assert!(is_agent_env_pair(b"NFUA_AGENT_READONLY", b"1"));
        assert!(!is_agent_env_pair(b"NFUA_AGENT_READONLY", b"0"));
        assert!(!is_agent_env_pair(b"NFUA_AGENT_READONLY", b""));
        assert!(is_agent_env_pair(b"NFUA_AUTOMATION", b"yes"));
        assert!(!is_agent_env_pair(b"NFUA_AUTOMATION", b"0"));
        assert!(environ_blob_is_agent(b"HOME=/tmp\0CLAUDECODE=1\0"));
        assert!(environ_blob_is_agent(b"HOME=/tmp\0NFUA_AGENT_READONLY=1"));
        assert!(!environ_blob_is_agent(b"HOME=/tmp\0CLAUDECODE=\0PATH=/bin\0"));
        assert!(!environ_blob_is_agent(b""));
        assert!(!environ_blob_is_agent(b"NOEQUALS\0"));
        let extra = vec!["MYBOT_".to_string(), String::new()];
        assert!(environ_blob_is_agent_with(b"MYBOT_X=1\0", &extra));
        assert!(!environ_blob_is_agent_with(b"OTHER=1\0", &extra));
        assert!(vars_are_agent([("AGY_X", "1")]));
        assert!(!vars_are_agent([("PATH", "/bin")]));
    }
}
