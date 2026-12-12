//! Steam Web API client & secure credential storage for `nfua-games-rs`.
//!
//! 1:1 parity with `nfua_games/webapi.py`:
//! - Stores the user's 32-hex Steam Web API key in Secret Service (`secret-tool`,
//!   label `"NFUA Game Library: Steam Web API key"`, attributes
//!   `app=io.github.nfuaos.Games kind=steam-web-api`), falling back to a restricted
//!   `0600` key file in `<config_dir>/steam-webapi.key` only when `secret-tool` is
//!   unavailable. Never prints, logs, or echoes the key.
//! - Resolves SteamID64 from explicit user entry (SteamID64 or Vanity URL via
//!   `ISteamUser/ResolveVanityURL/v1/`) or from Steam's `config/loginusers.vdf`.
//! - Fetches owned games + playtime + artwork URLs via `IPlayerService/GetOwnedGames/v1/`
//!   (sending key via `x-webapi-key` header, retrying with `?key=` if 401/403) and caches
//!   the result in `~/.cache/nfua/games/owned.json` (matching `library.rs`).

use nfua_common_rs::i18n;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::library;
use crate::store;
use crate::vdf;

pub const API_BASE: &str = "https://api.steampowered.com";
pub const KEY_PAGE: &str = "https://steamcommunity.com/dev/apikey";
const SECRET_LABEL: &str = "NFUA Game Library: Steam Web API key";
const SECRET_ATTRS: &[&str] = &["app", "io.github.nfuaos.Games", "kind", "steam-web-api"];
const DAY_SECS: i64 = 24 * 3600;

fn in_test() -> bool {
    env::var("NFUA_COMMON_HIDDEN").ok().as_deref() == Some("1")
        || env::var("NFUA_GAMES_TEST").ok().as_deref() == Some("1")
        || env::var("NFUA_GAMES_STEAM_API").ok().is_some_and(|s| !s.is_empty())
}

pub fn api_base() -> Result<String, String> {
    if let Ok(v) = env::var("NFUA_GAMES_STEAM_API") {
        let t = v.trim().trim_end_matches('/');
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    if in_test() {
        return Err("test harness without a stand-in API ($NFUA_GAMES_STEAM_API): no network".into());
    }
    Ok(API_BASE.to_string())
}

pub fn cdn_bases() -> Result<Vec<String>, String> {
    if let Ok(v) = env::var("NFUA_GAMES_STEAM_CDN") {
        let t = v.trim().trim_end_matches('/');
        if !t.is_empty() {
            return Ok(vec![t.to_string()]);
        }
    }
    if in_test() {
        return Err("test harness without a stand-in CDN: no network".into());
    }
    Ok(vec![
        "https://shared.cloudflare.steamstatic.com/store_item_assets/steam/apps".into(),
        "https://cdn.cloudflare.steamstatic.com/steam/apps".into(),
    ])
}

pub fn owned_cache_path() -> PathBuf {
    store::cache_dir().join("owned.json")
}

pub fn cover_cache_dir() -> PathBuf {
    store::cache_dir().join("covers")
}

fn fallback_key_path() -> PathBuf {
    store::config_dir().join("steam-webapi.key")
}

fn account_config_path() -> PathBuf {
    store::config_dir().join("steam-account.json")
}

pub fn validate_api_key(raw: &str) -> Result<String, String> {
    let k = raw.trim();
    if k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(k.to_string())
    } else {
        Err(i18n::tr("That does not look like a Steam Web API key (expected 32 hex characters).").into())
    }
}

fn find_exe(name: &str) -> Option<PathBuf> {
    let pv = env::var_os("PATH")?;
    for d in env::split_paths(&pv) {
        let p = d.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn use_file_key_backend() -> bool {
    env::var("NFUA_GAMES_KEY_FILE_ONLY").ok().as_deref() == Some("1")
        || find_exe("secret-tool").is_none()
}

pub fn save_key(raw_key: &str) -> Result<(), String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let key = validate_api_key(raw_key)?;
    if !use_file_key_backend() {
        if let Some(st) = find_exe("secret-tool") {
            let mut child = Command::new(st)
                .arg("store")
                .arg(format!("--label={SECRET_LABEL}"))
                .args(SECRET_ATTRS)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("secret-tool spawn failed: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(key.as_bytes());
            }
            if let Ok(out) = child.wait_with_output() {
                if out.status.success() {
                    let _ = fs::remove_file(fallback_key_path());
                    return Ok(());
                }
            }
        }
    }
    // Restricted 0600 fallback file
    let p = fallback_key_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("key.tmp");
    // Created 0600 from the first byte (never briefly world-readable under the umask).
    let _ = fs::remove_file(&tmp);
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(key.as_bytes()).map_err(|e| e.to_string())?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
    Ok(())
}

fn lookup_key() -> Result<Option<String>, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    if !use_file_key_backend() {
        if let Some(st) = find_exe("secret-tool") {
            if let Ok(out) = Command::new(st)
                .arg("lookup")
                .args(SECRET_ATTRS)
                .stdin(Stdio::null())
                .output()
            {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return Ok(Some(s));
                    }
                }
            }
        }
    }
    if let Ok(s) = fs::read_to_string(fallback_key_path()) {
        let trimmed = s.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed));
        }
    }
    Ok(None)
}

pub fn has_key() -> bool {
    if library::automation_gate().is_some() {
        return fallback_key_path().is_file();
    }
    lookup_key().ok().flatten().is_some()
}

pub fn forget_key() -> Result<(), String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    if !use_file_key_backend() {
        if let Some(st) = find_exe("secret-tool") {
            let _ = Command::new(st)
                .arg("clear")
                .args(SECRET_ATTRS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = fs::remove_file(fallback_key_path());
    let _ = fs::remove_file(owned_cache_path());
    Ok(())
}

pub fn saved_account() -> Option<String> {
    let text = fs::read_to_string(account_config_path()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("account")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_account(account: &str) -> Result<(), String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let p = account_config_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let trimmed = account.trim();
    if trimmed.is_empty() {
        let _ = fs::remove_file(&p);
        return Ok(());
    }
    let body = serde_json::to_string_pretty(&json!({ "account": trimmed }))
        .map_err(|e| e.to_string())?;
    fs::write(&p, body).map_err(|e| e.to_string())
}

/// Detect the most recent SteamID64 from Steam's `config/loginusers.vdf`.
pub fn detect_steamid64(steam_root: Option<&Path>) -> Option<String> {
    let root = steam_root
        .map(Path::to_path_buf)
        .or_else(library::find_steam_root)?;
    let login_vdf = root.join("config").join("loginusers.vdf");
    let text = fs::read_to_string(&login_vdf).ok()?;
    let parsed = vdf::parse_vdf(&text);
    let users = parsed.get_path(&["users"])?.as_map()?;
    let mut best: Option<((bool, i64), String)> = None;
    for (sid, node) in users {
        if !sid.bytes().all(|b| b.is_ascii_digit()) || sid.len() < 15 {
            continue;
        }
        let recent = node.get_str("MostRecent") == Some("1");
        let ts = node.get_i64("Timestamp").unwrap_or(0);
        let rank = (recent, ts);
        if best.as_ref().is_none_or(|b| rank > b.0) {
            best = Some((rank, sid.clone()));
        }
    }
    best.map(|(_, sid)| sid)
}

fn curl_get_json(url: &str, key: &str) -> Result<Value, String> {
    let curl = find_exe("curl").ok_or_else(|| i18n::tr("curl is not installed").to_string())?;
    for mode in ["header", "param"] {
        let mut cmd = Command::new(&curl);
        cmd.args([
            "-sS",
            "--max-time",
            "20",
            "-A",
            "nfua-games",
            "-w",
            "\n%{http_code}",
        ]);
        // The key never goes into argv (readable by every local user in /proc/*/cmdline):
        // URL and header are handed to curl as a config file on stdin (`-K -`).
        let config = curl_key_config(url, key, mode == "header");
        cmd.args(["-K", "-"]);
        let out = run_with_stdin(&mut cmd, config.as_bytes())
            .map_err(|e| format!("Steam could not be reached ({e})"))?;
        if !out.status.success() {
            return Err(i18n::tr("Steam could not be reached (network error)").into());
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let (body, code_str) = raw.rsplit_once('\n').unwrap_or((&raw, "0"));
        let code: u16 = code_str.trim().parse().unwrap_or(0);
        if (code == 401 || code == 403) && mode == "header" {
            continue;
        }
        if code != 200 {
            let note = if code == 401 || code == 403 {
                i18n::tr(" (key refused)")
            } else {
                ""
            };
            return Err(format!("Steam answered HTTP {code}{note}"));
        }
        return serde_json::from_str::<Value>(body)
            .map_err(|_| i18n::tr("Steam returned invalid JSON").to_string());
    }
    Err(i18n::tr("Steam refused the API key").into())
}

/// Quote a value for a curl config file (`"..."` with `\\` and `"` escaped, no newlines).
fn curl_config_quote(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// curl config carrying the request URL and the API key (as header or `key=` query).
fn curl_key_config(url: &str, key: &str, as_header: bool) -> String {
    if as_header {
        format!(
            "url = {}\nheader = {}\n",
            curl_config_quote(url),
            curl_config_quote(&format!("x-webapi-key: {key}"))
        )
    } else {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("url = {}\n", curl_config_quote(&format!("{url}{sep}key={key}")))
    }
}

fn run_with_stdin(cmd: &mut Command, input: &[u8]) -> std::io::Result<std::process::Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child.wait_with_output()
}

/// Resolve a SteamID64 or Steam Vanity URL name to a 17-digit SteamID64.
pub fn resolve_steamid(input: &str, key: &str, base: &str) -> Result<String, String> {
    let trimmed = input
        .trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    if trimmed.is_empty() {
        return Err("Empty SteamID64 or vanity name".into());
    }
    if trimmed.len() >= 15 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(trimmed.to_string());
    }
    let encoded: String = trimmed
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let url = format!("{base}/ISteamUser/ResolveVanityURL/v1/?vanityurl={encoded}&format=json");
    let data = curl_get_json(&url, key)?;
    let resp = data.get("response").and_then(Value::as_object);
    let ok = resp.and_then(|r| r.get("success")).and_then(Value::as_i64) == Some(1);
    if ok {
        if let Some(sid) = resp.and_then(|r| r.get("steamid")).and_then(Value::as_str) {
            return Ok(sid.to_string());
        }
    }
    Err(format!("Could not resolve Steam vanity URL {trimmed:?}"))
}

pub fn cached_owned() -> Option<Value> {
    let text = fs::read_to_string(owned_cache_path()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if v.get("games").and_then(Value::as_array).is_some() {
        Some(v)
    } else {
        None
    }
}

pub fn refresh(force: bool, account_override: Option<&str>) -> Result<Value, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    let now = store::now_unix();
    if !force {
        if let Some(cached) = cached_owned() {
            let fetched = cached.get("fetched").and_then(Value::as_i64).unwrap_or(0);
            if now - fetched < DAY_SECS {
                return Ok(cached);
            }
        }
    }
    let key = lookup_key()?.ok_or_else(|| "No Steam Web API key saved.".to_string())?;
    let base = api_base()?;

    let raw_acct = account_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(saved_account)
        .or_else(|| detect_steamid64(None))
        .ok_or_else(|| "No Steam account found (enter your SteamID64 or vanity name).".to_string())?;
    let sid = resolve_steamid(&raw_acct, &key, &base)?;

    let url = format!(
        "{base}/IPlayerService/GetOwnedGames/v1/?steamid={sid}&include_appinfo=1&include_played_free_games=1&format=json"
    );
    let data = curl_get_json(&url, &key)?;
    let mut games = Vec::new();
    if let Some(arr) = data
        .get("response")
        .and_then(|r| r.get("games"))
        .and_then(Value::as_array)
    {
        for x in arr {
            let Some(appid) = x
                .get("appid")
                .and_then(|a| a.as_u64().map(|n| n.to_string()).or_else(|| a.as_str().map(String::from)))
            else {
                continue;
            };
            let name = x
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let playtime = x
                .get("playtime_forever")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let last_played = x
                .get("rtime_last_played")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let portrait_url = format!(
                "https://shared.cloudflare.steamstatic.com/store_item_assets/steam/apps/{appid}/library_600x900_2x.jpg"
            );
            games.push(json!({
                "appid": appid,
                "name": name,
                "playtime": playtime,
                "last_played": last_played,
                "portrait_url": portrait_url,
            }));
        }
    }

    let out = json!({
        "format": 1,
        "fetched": now,
        "steamid": sid,
        "games": games,
    });
    let cache_p = owned_cache_path();
    if let Some(parent) = cache_p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = cache_p.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &cache_p).map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn status_json() -> Value {
    let cached = cached_owned();
    let count = cached
        .as_ref()
        .and_then(|c| c.get("games"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let fetched = cached
        .as_ref()
        .and_then(|c| c.get("fetched"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let steamid = cached
        .as_ref()
        .and_then(|c| c.get("steamid"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(saved_account)
        .or_else(|| detect_steamid64(None));
    json!({
        "has_key": has_key(),
        "steamid": steamid,
        "cached_games": count,
        "fetched": fetched,
        "cache_file": owned_cache_path().to_string_lossy(),
        "key_page": KEY_PAGE,
    })
}

#[allow(dead_code)]
pub fn fetch_cover(appid: &str) -> Option<PathBuf> {
    if library::automation_gate().is_some() {
        return None;
    }
    // Steam app ids are decimal: anything else (e.g. `../x`) must never become a path.
    if appid.is_empty() || appid.len() > 20 || !appid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let dest = cover_cache_dir().join(format!("{appid}-portrait.jpg"));
    if dest.is_file() {
        return Some(dest);
    }
    let bases = cdn_bases().ok()?;
    let curl = find_exe("curl")?;
    let _ = fs::create_dir_all(cover_cache_dir());
    for base in bases {
        for name in ["library_600x900_2x.jpg", "library_600x900.jpg", "header.jpg"] {
            let url = format!("{base}/{appid}/{name}");
            let Ok(out) = Command::new(&curl)
                .args(["-sSfL", "--max-time", "15", "-A", "nfua-games", &url])
                .stdin(Stdio::null())
                .output()
            else {
                continue;
            };
            if out.status.success()
                && (out.stdout.starts_with(b"\xff\xd8\xff")
                    || out.stdout.starts_with(b"\x89PNG\r\n\x1a\n"))
            {
                let tmp = dest.with_extension("jpg.tmp");
                if fs::write(&tmp, &out.stdout).is_ok() && fs::rename(&tmp, &dest).is_ok() {
                    return Some(dest);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    #[test]
    fn test_validate_key_and_standin_get_owned_games() {
        assert!(validate_api_key("not-a-key").is_err());
        let valid = "0123456789abcdef0123456789ABCDEF";
        assert_eq!(validate_api_key(valid).unwrap(), valid);

        // Stand-in HTTP server for GetOwnedGames + ResolveVanityURL
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut req = [0u8; 2048];
                let n = stream.read(&mut req).unwrap_or(0);
                let txt = String::from_utf8_lossy(&req[..n]);
                let body = if txt.contains("ResolveVanityURL") {
                    r#"{"response":{"success":1,"steamid":"76561198000000001"}}"#
                } else {
                    r#"{"response":{"game_count":2,"games":[{"appid":570,"name":"Dota 2","playtime_forever":1200,"rtime_last_played":1700000000},{"appid":620,"name":"Portal 2","playtime_forever":90,"rtime_last_played":1690000000}]}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let sid = resolve_steamid("gabelogan", valid, &base).unwrap();
        assert_eq!(sid, "76561198000000001");
        let data = curl_get_json(
            &format!("{base}/IPlayerService/GetOwnedGames/v1/?steamid={sid}&format=json"),
            valid,
        )
        .unwrap();
        assert_eq!(data["response"]["games"].as_array().unwrap().len(), 2);
        let _ = srv.join();
    }

    #[test]
    fn key_config_quotes_and_never_breaks_lines() {
        let key = "0123456789abcdef0123456789ABCDEF";
        let hdr = curl_key_config("http://h/x?a=1", key, true);
        assert_eq!(hdr, format!("url = \"http://h/x?a=1\"\nheader = \"x-webapi-key: {key}\"\n"));
        let q = curl_key_config("http://h/x?a=1", key, false);
        assert_eq!(q, format!("url = \"http://h/x?a=1&key={key}\"\n"));
        // A hostile base cannot inject extra curl options through quotes or newlines.
        let evil = curl_key_config("http://h/\"\noutput = \"/tmp/x", key, true);
        assert_eq!(evil.lines().count(), 2);
        assert!(evil.starts_with("url = \"http://h/\\\"output = \\\"/tmp/x\"\n"));
    }

    #[test]
    fn fetch_cover_rejects_non_numeric_appids() {
        for bad in ["", "../../etc/passwd", "570/../../x", "12a", "1234567890123456789012"] {
            assert!(fetch_cover(bad).is_none(), "{bad:?}");
        }
    }
}
