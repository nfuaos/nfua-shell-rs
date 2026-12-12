//! 1-Click Opt-In Leaderboard Upload for NFUA Performance Index (NFUA-IDX v3.0).
//!
//! Strictly opt-in: never transmits anything without explicit user confirmation.
//! Blocks Quick Run submissions and automated agent sessions. Uses a persistent local random salt
//! (`0600` in state_dir("bench")) so `rig_hash` is anonymous.

use crate::settings::{APP, DATA_APP, VERSION};
use crate::sha256::sha256_hex;
use crate::{benchmarks, history, privacy, safety, scoring, sysinfo};
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://nfuaos.org";
pub const MAX_PAYLOAD_BYTES: usize = 15 * 1024;
pub const MAX_RAW_METRICS_CHARS: usize = 4000;
pub const MAX_ENV_CHARS: usize = 1024;
const ALLOWED_FORM_FACTORS: &[&str] = &["desktop", "laptop", "handheld", "server"];

pub fn salt_path() -> PathBuf {
    paths::ensure_app_dir(paths::XdgKind::State, DATA_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::State).join("nfua").join(DATA_APP))
        .join("rig_salt.txt")
}

pub fn get_or_create_salt() -> Result<String, String> {
    let p = salt_path();
    if let Ok(s) = fs::read_to_string(&p) {
        let trimmed = s.trim();
        if trimmed.len() >= 32 {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut bytes = [0u8; 32];
    // SAFETY: `getrandom` fills 32 cryptographically random bytes.
    let rc = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if rc != bytes.len() as isize {
        return Err("getrandom failed for local salt".into());
    }
    let mut salt = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut salt, "{b:02x}");
    }
    let tmp = PathBuf::from(format!("{}.tmp.{}", p.display(), std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.write_all(format!("{salt}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    drop(f);
    fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
    Ok(salt)
}

pub fn normalize_hw(text: &str) -> String {
    let clean = privacy::sanitize_text(text, &[]);
    clean
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn compute_rig_hash(specs: &Map<String, Value>, salt: Option<&str>) -> Result<String, String> {
    let norm_cpu = normalize_hw(specs.get("cpu").and_then(Value::as_str).unwrap_or("unknown"));
    let norm_gpu = normalize_hw(specs.get("gpu").and_then(Value::as_str).unwrap_or("unknown"));
    let ram_str = if let Some(v) = specs.get("ram_gb") {
        if let Some(i) = v.as_i64() {
            i.to_string()
        } else if let Some(f) = v.as_f64() {
            format!("{f}")
        } else {
            "0".to_string()
        }
    } else {
        let ex = scoring::extract_ram_gb(Some(specs));
        if ex > 0.0 {
            if (ex - ex.round()).abs() < 1e-6 {
                format!("{}", ex.round() as i64)
            } else {
                format!("{ex}")
            }
        } else {
            "0".to_string()
        }
    };
    let norm_storage = normalize_hw(
        specs
            .get("storage")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
    );
    let local_salt = match salt {
        Some(s) => s.to_string(),
        None => get_or_create_salt()?,
    };
    let raw = format!("{norm_cpu}|{norm_gpu}|{ram_str}|{norm_storage}|{local_salt}");
    Ok(sha256_hex(raw.as_bytes()))
}

pub fn collect_raw_checksums(result: &Value) -> String {
    let cats = result.get("categories").and_then(Value::as_object);
    let mut parts: Vec<String> = Vec::with_capacity(6);
    for k in scoring::CATEGORY_ORDER {
        let chk = cats
            .and_then(|c| c.get(k))
            .and_then(|r| r.get("raw"))
            .and_then(|r| r.get("checksum"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        parts.push(chk);
    }
    parts.join("|")
}

pub fn collect_checksums_dict(result: &Value) -> Map<String, Value> {
    let cats = result.get("categories").and_then(Value::as_object);
    let mut out = Map::new();
    for k in scoring::CATEGORY_ORDER {
        let chk = cats
            .and_then(|c| c.get(k))
            .and_then(|r| r.get("raw"))
            .and_then(|r| r.get("checksum"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        out.insert(k.to_string(), Value::String(chk));
    }
    out
}

pub fn compute_build_commitment(
    build_hash_hex: &str,
    nonce: &str,
    raw_checksums_str: &str,
) -> String {
    let msg = format!("{build_hash_hex}{nonce}{raw_checksums_str}");
    sha256_hex(msg.as_bytes())
}

pub fn can_submit_env(result: &Value, env_map: &HashMap<String, String>) -> (bool, String) {
    if let Some(why) = safety::gate_env(env_map) {
        return (false, why);
    }
    let has_cats = result
        .get("categories")
        .and_then(Value::as_object)
        .map(|c| !c.is_empty())
        .unwrap_or(false);
    if !has_cats {
        return (
            false,
            nfua_common_rs::i18n::tr("Run a Full Calibration benchmark before submitting.").into(),
        );
    }
    if result.get("quick").and_then(Value::as_bool).unwrap_or(false) {
        return (
            false,
            nfua_common_rs::i18n::tr(
                "Quick Run results cannot be submitted to the leaderboard. Run a Full Benchmark.",
            )
            .into(),
        );
    }
    (true, String::new())
}

pub fn can_submit(result: &Value) -> (bool, String) {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    can_submit_env(result, &env_map)
}

/// Accept only well-formed `https://` URLs with a non-empty host; return `""` otherwise.
pub fn sanitize_share_url(url: Option<&str>) -> String {
    let Some(raw) = url else { return String::new() };
    let s = raw.trim();
    if s.is_empty()
        || s.chars()
            .any(|ch| ch.is_whitespace() || (ch as u32) < 0x20 || (ch as u32) == 0x7f)
    {
        return String::new();
    }
    // `get` instead of `[..8]`: a multi-byte char straddling byte 8 must not panic.
    let Some(rest) = s
        .get(..8)
        .filter(|p| p.eq_ignore_ascii_case("https://"))
        .and_then(|_| s.get(8..))
        .filter(|r| !r.is_empty())
    else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return String::new();
    }
    // Reject unbalanced IPv6 brackets
    if authority.contains('[') && (!authority.starts_with('[') || !authority.contains(']')) {
        return String::new();
    }
    // Host portion (strip optional :port)
    let host = if authority.starts_with('[') {
        authority.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return String::new();
    }
    format!("https://{rest}")
}

fn normalize_form_factor(form_factor: &str, is_vm: bool) -> &'static str {
    if is_vm {
        return "server";
    }
    let ff = form_factor.trim().to_ascii_lowercase();
    if ff == "vm" {
        return "server";
    }
    for &allowed in ALLOWED_FORM_FACTORS {
        if ff == allowed {
            return allowed;
        }
    }
    "desktop"
}

fn clean_handle(display_handle: &str, extra_redact: &[&str]) -> String {
    let raw = privacy::sanitize_text(display_handle.trim(), extra_redact);
    let safe: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '.' | '-'))
        .collect::<String>()
        .trim()
        .chars()
        .take(24)
        .collect();
    if safe.len() >= 2 {
        safe
    } else {
        "Anonymous Rig".to_string()
    }
}

fn compact_raw_metrics(cats: &Map<String, Value>) -> Result<Value, String> {
    let empty = Map::new();
    let get_raw = |k: &str| -> &Map<String, Value> {
        cats.get(k)
            .and_then(|r| r.get("raw"))
            .and_then(Value::as_object)
            .unwrap_or(&empty)
    };
    let cs_raw = get_raw("cpu_single");
    let cm_raw = get_raw("cpu_multi");
    let mem_raw = get_raw("memory");
    let gpu_raw = get_raw("graphics_3d");
    let st_raw = get_raw("storage");
    let dm_raw = get_raw("desktop_media");

    let qd1 = st_raw
        .get("qd1_rand_read_iops")
        .or_else(|| st_raw.get("rand_read_iops"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let qd32 = st_raw
        .get("qd32_rand_read_iops")
        .or_else(|| st_raw.get("qd32_read_iops"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let rm = json!({
        "cpu_single": {
            "mops": scoring::round_dec(cs_raw.get("mops").and_then(Value::as_f64).unwrap_or(0.0), 3),
        },
        "cpu_multi": {
            "mops": scoring::round_dec(cm_raw.get("mops").and_then(Value::as_f64).unwrap_or(0.0), 3),
            "threads": cm_raw.get("threads").and_then(Value::as_i64).unwrap_or(1),
        },
        "memory": {
            "bandwidth_gb_s": scoring::round_dec(mem_raw.get("bandwidth_gb_s").and_then(Value::as_f64).unwrap_or(0.0), 3),
            "latency_ns": scoring::round_dec(mem_raw.get("latency_ns").and_then(Value::as_f64).unwrap_or(0.0), 2),
        },
        "graphics_3d": {
            "mpix_s": scoring::round_dec(gpu_raw.get("mpix_s").and_then(Value::as_f64).unwrap_or(0.0), 2),
            "software_renderer": gpu_raw.get("software_renderer").and_then(Value::as_bool).unwrap_or(false),
        },
        "storage": {
            "rand_read_iops": scoring::round_dec(qd1, 1),
            "qd1_read_iops": scoring::round_dec(qd1, 1),
            "qd32_read_iops": scoring::round_dec(qd32, 1),
            "seq_read_mb_s": scoring::round_dec(st_raw.get("seq_read_mb_s").and_then(Value::as_f64).unwrap_or(0.0), 2),
            "seq_write_mb_s": scoring::round_dec(st_raw.get("seq_write_mb_s").and_then(Value::as_f64).unwrap_or(0.0), 2),
            "direct_io": st_raw.get("direct_io").and_then(Value::as_bool) != Some(false),
        },
        "desktop_media": {
            "fps_1080p_eq": scoring::round_dec(dm_raw.get("fps_1080p_eq").and_then(Value::as_f64).unwrap_or(0.0), 2),
        },
    });
    let encoded = serde_json::to_string(&rm).map_err(|e| e.to_string())?;
    if encoded.len() >= MAX_RAW_METRICS_CHARS {
        return Err(format!(
            "raw_metrics exceeds 4000-char limit ({} chars)",
            encoded.len()
        ));
    }
    Ok(rm)
}

fn ram_gb_int(specs: &Map<String, Value>) -> i64 {
    let val = scoring::extract_ram_gb(Some(specs));
    if val > 0.0 {
        scoring::py_round(val).clamp(1, 4096)
    } else {
        1
    }
}

fn limiting_factor_text(res: &Value, total_elo: i64, extra_redact: &[&str]) -> String {
    let Some(weak) = res.get("weakest").and_then(Value::as_object) else {
        return "Balanced".to_string();
    };
    if weak.get("balanced").and_then(Value::as_bool).unwrap_or(false)
        || weak.get("key").map(Value::is_null).unwrap_or(true)
    {
        return "Balanced".to_string();
    }
    let label = {
        let s = privacy::sanitize_text(
            weak.get("label").and_then(Value::as_str).unwrap_or(""),
            extra_redact,
        );
        if s.is_empty() {
            "Balanced".to_string()
        } else {
            s
        }
    };
    let w_elo = weak
        .get("elo")
        .or_else(|| weak.get("points"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let drag = total_elo - w_elo;
    if drag >= 120 {
        format!("{label} (-{drag} ELO)")
    } else {
        label
    }
}

pub fn build_submit_payload(
    result: &Value,
    display_handle: &str,
    form_factor: Option<&str>,
    nonce: &str,
    salt: Option<&str>,
    extra_redact: &[&str],
) -> Result<Value, String> {
    let empty = Map::new();
    let specs_raw = result
        .get("specs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let specs = privacy::sanitize_specs(specs_raw, extra_redact);

    let (is_vm, virt_str) = if specs.contains_key("is_vm") {
        let iv = specs.get("is_vm").and_then(Value::as_bool).unwrap_or(false);
        let vs = privacy::sanitize_text(
            specs.get("virt").and_then(Value::as_str).unwrap_or("none"),
            extra_redact,
        );
        (iv, if vs.is_empty() { "none".to_string() } else { vs })
    } else {
        let (iv, v) = sysinfo::detect_virtualization();
        let vs = privacy::sanitize_text(&v, extra_redact);
        (iv, if vs.is_empty() { "none".to_string() } else { vs })
    };

    let detected_ff = form_factor
        .map(String::from)
        .or_else(|| {
            specs
                .get("form_factor")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_else(|| sysinfo::detect_form_factor(is_vm));
    let ff = normalize_form_factor(&detected_ff, is_vm);

    let mut env_obj = json!({"is_vm": is_vm, "virt": virt_str});
    if serde_json::to_string(&env_obj).unwrap_or_default().len() > MAX_ENV_CHARS {
        let trunc: String = virt_str.chars().take(64).collect();
        env_obj = json!({"is_vm": is_vm, "virt": trunc});
    }

    let cats = result
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cat_elo = |k: &str| -> i64 {
        cats.get(k)
            .and_then(|r| r.get("elo").or_else(|| r.get("points")))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };

    let total_elo = history::run_elo(result);
    let b_hash = result
        .get("build_hash")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(benchmarks::build_hash);
    let chk_str = collect_raw_checksums(result);
    let commitment = compute_build_commitment(&b_hash, nonce, &chk_str);

    let trunc = |s: &str, max: usize, fallback: &str| -> String {
        let c: String = privacy::sanitize_text(s, extra_redact)
            .chars()
            .take(max)
            .collect();
        if c.is_empty() {
            fallback.to_string()
        } else {
            c
        }
    };

    let payload = json!({
        "handle": clean_handle(display_handle, extra_redact),
        "form_factor": ff,
        "is_vm": is_vm,
        "env": env_obj,
        "os_version": trunc(specs.get("os").and_then(Value::as_str).unwrap_or(""), 48, "NFUA OS"),
        "index_version": "3.0",
        "season": "2026",
        "cpu_model": trunc(specs.get("cpu").and_then(Value::as_str).unwrap_or(""), 96, "Unknown CPU"),
        "gpu_model": trunc(specs.get("gpu").and_then(Value::as_str).unwrap_or(""), 96, "Unknown GPU"),
        "ram_gb": ram_gb_int(&specs),
        "storage_model": trunc(specs.get("storage").and_then(Value::as_str).unwrap_or(""), 96, "NVMe / SSD"),
        "display_info": trunc(specs.get("display").and_then(Value::as_str).unwrap_or(""), 64, ""),
        "total_score": total_elo,
        "cpu_single": cat_elo("cpu_single"),
        "cpu_multi": cat_elo("cpu_multi"),
        "memory_score": cat_elo("memory"),
        "gpu_3d": cat_elo("graphics_3d"),
        "storage_score": cat_elo("storage"),
        "media_score": cat_elo("desktop_media"),
        "limiting_factor": limiting_factor_text(result, total_elo, extra_redact),
        "from_export": true,
        "quick": false,
        "rig_hash": compute_rig_hash(&specs, salt)?,
        "nonce": nonce,
        "build_commitment": commitment,
        "checksums": Value::Object(collect_checksums_dict(result)),
        "raw_metrics": compact_raw_metrics(cats)?,
    });

    let encoded = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    if encoded.len() >= MAX_PAYLOAD_BYTES {
        return Err(format!(
            "Submission payload exceeds 15 KB limit ({} bytes)",
            encoded.len()
        ));
    }
    Ok(payload)
}

fn http_post_json(url: &str, body: &[u8], timeout_sec: u64) -> Result<(u16, String), String> {
    let ua = format!("{APP}/{VERSION}");
    if let Some(rest) = url.strip_prefix("http://") {
        let (host_port, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let addr_str = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        let addr = addr_str
            .to_socket_addrs()
            .map_err(|e| format!("Could not resolve {addr_str}: {e}"))?
            .next()
            .ok_or_else(|| format!("No address for {addr_str}"))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(timeout_sec.max(1)))
            .map_err(|e| format!("Could not reach server: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout_sec.max(1))));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(timeout_sec.max(1))));

        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nUser-Agent: {ua}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.write_all(body))
            .map_err(|e| format!("HTTP write failed: {e}"))?;

        let mut resp_bytes = Vec::new();
        let _ = stream.take(65536).read_to_end(&mut resp_bytes);
        let resp_str = String::from_utf8_lossy(&resp_bytes);
        let (head, resp_body) = resp_str.split_once("\r\n\r\n").unwrap_or((&resp_str, ""));
        let status_line = head.lines().next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        return Ok((status, resp_body.to_string()));
    }

    // HTTPS via `curl` (stdin body so nothing leaks in argv)
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            &timeout_sec.max(1).to_string(),
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-H",
            "Accept: application/json",
            "-H",
            &format!("User-Agent: {ua}"),
            "-w",
            "\n%{http_code}",
            "--data-binary",
            "@-",
            "--url",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("Could not reach leaderboard server: {err}"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some((resp_body, code_str)) = stdout.rsplit_once('\n') {
        let code: u16 = code_str.trim().parse().unwrap_or(0);
        Ok((code, resp_body.to_string()))
    } else {
        Ok((0, stdout.into_owned()))
    }
}

pub fn fetch_nonce(base_url: &str, timeout_sec: u64) -> Result<String, String> {
    let url = format!("{}/api/leaderboard/nonce", base_url.trim_end_matches('/'));
    let (status, body) = http_post_json(&url, b"{}", timeout_sec)?;
    if status == 404 {
        return Ok(String::new());
    }
    if !(200..300).contains(&status) {
        return Err(format!("Leaderboard nonce error (HTTP {status})"));
    }
    let data: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
    Ok(data
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

pub fn submit(
    result: &Value,
    display_handle: &str,
    form_factor: Option<&str>,
    base_url: &str,
    timeout_sec: u64,
    salt: Option<&str>,
    extra_redact: &[&str],
) -> Result<Value, String> {
    if let Some(why) = safety::gate() {
        return Err(why);
    }
    let (allowed, reason) = can_submit(result);
    if !allowed {
        return Err(reason);
    }

    let nonce = fetch_nonce(base_url, timeout_sec.min(5))?;
    let payload = build_submit_payload(
        result,
        display_handle,
        form_factor,
        &nonce,
        salt,
        extra_redact,
    )?;
    let body = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    if body.len() >= MAX_PAYLOAD_BYTES {
        return Err(format!(
            "Submission payload exceeds 15 KB limit ({} bytes)",
            body.len()
        ));
    }

    let url = format!("{}/api/leaderboard", base_url.trim_end_matches('/'));
    let (status, resp_raw) = http_post_json(&url, body.as_bytes(), timeout_sec)?;
    if !(200..300).contains(&status) {
        let snippet: String = resp_raw.trim().chars().take(256).collect();
        return Err(format!("Leaderboard upload failed (HTTP {status}): {snippet}"));
    }
    let resp_data: Value = if resp_raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(resp_raw.trim())
            .map_err(|e| format!("Invalid server response: {e}"))?
    };

    let total_score = payload
        .get("total_score")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let fallback_wp = result
        .get("world_percentile")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| scoring::world_percentile(total_score));
    let out_pct = resp_data
        .get("top_pct")
        .or_else(|| resp_data.get("world_percentile"))
        .and_then(Value::as_i64)
        .map(|n| n.clamp(1, 99))
        .unwrap_or(fallback_wp);
    let top_pct_label = format!("Top {out_pct}% in the world");
    let share_url = sanitize_share_url(resp_data.get("share_url").and_then(Value::as_str));

    let mut updates = Map::new();
    updates.insert("world_percentile".into(), json!(out_pct));
    updates.insert("world_label".into(), json!(top_pct_label));
    updates.insert("top_pct_label".into(), json!(top_pct_label));
    if !share_url.is_empty() {
        updates.insert("share_url".into(), json!(share_url));
    }
    for k in [
        "better_than_pct",
        "elo_total",
        "tier_id",
        "tier_name",
        "personal_best",
        "run_count",
    ] {
        if let Some(v) = resp_data.get(k) {
            if !v.is_null() {
                updates.insert(k.to_string(), v.clone());
            }
        }
    }

    if let Some(rid) = result.get("id").and_then(Value::as_str) {
        if safety::can_save_history(&history::path()) {
            history::update_run(rid, &updates);
        }
    }

    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("world_percentile".into(), json!(out_pct));
    out.insert("top_pct".into(), json!(out_pct));
    out.insert("top_pct_label".into(), json!(top_pct_label));
    out.insert("share_url".into(), json!(share_url));
    out.insert("payload_bytes".into(), json!(body.len()));
    out.insert(
        "rig_hash".into(),
        payload.get("rig_hash").cloned().unwrap_or(json!("")),
    );
    for k in [
        "better_than_pct",
        "elo_total",
        "tier_id",
        "tier_name",
        "personal_best",
        "run_count",
    ] {
        if let Some(v) = resp_data.get(k) {
            if !v.is_null() {
                out.insert(k.to_string(), v.clone());
            }
        }
    }
    Ok(Value::Object(out))
}
