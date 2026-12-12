//! Configuration, paths, memory-cap detection, file-kind classification,
//! secret detection/scrubbing, and glob exclusion engine mirroring `nfua-search/config.py`
//! and `nfua-search/extract.py`.

use crate::mounts::{is_pseudo_path, run_with_timeout, safe_resolve, MountClass, MountTable};
use crate::textutil::split_words;
use nfua_common_rs::{config, paths};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const NAME: &str = "nfua-search";
pub const APP: &str = "search";

// Entry flags (matching db.py)
pub const F_DIR: u8 = 1;
pub const F_HIDDEN: u8 = 2;
pub const F_LINK: u8 = 4;
pub const F_SECRET: u8 = 8;
pub const F_SKIPPED: u8 = 16;
pub const F_PRIVATE: u8 = 32;

// Entry kinds (matching db.py)
pub const K_OTHER: u8 = 0;
pub const K_FOLDER: u8 = 1;
pub const K_DOC: u8 = 2;
pub const K_PICTURE: u8 = 3;
pub const K_VIDEO: u8 = 4;
pub const K_MUSIC: u8 = 5;
pub const K_ARCHIVE: u8 = 6;
pub const K_CODE: u8 = 7;
pub const K_PROGRAM: u8 = 8;

pub const KIND_NAMES: [&str; 9] = [
    "other",
    "folder",
    "document",
    "picture",
    "video",
    "music",
    "archive",
    "code",
    "program",
];

// Content indexing states (matching db.py)
pub const C_NONE: u8 = 0;
pub const C_DONE: u8 = 2;
pub const C_SECRET: u8 = 3;
pub const C_TOOBIG: u8 = 5;

pub fn kind_cat(kind: u8) -> &'static str {
    match kind {
        K_FOLDER => "folders",
        K_DOC => "documents",
        K_PICTURE => "pictures",
        K_VIDEO => "videos",
        K_MUSIC => "music",
        _ => "files",
    }
}

pub fn env_override(key: &str) -> Option<String> {
    env::var(format!("NFUA_SEARCH_{key}"))
        .ok()
        .filter(|s| !s.is_empty())
}

/// Optional test sandbox fence (`NFUA_SEARCH_FENCE=<dir>[:<dir>...]`).
pub fn fence_dirs() -> Vec<PathBuf> {
    env_override("FENCE")
        .map(|raw| {
            raw.split(':')
                .filter(|s| !s.is_empty())
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)))
                .collect()
        })
        .unwrap_or_default()
}

/// Path to NFUA Startup's `config.json` (read-only) for `memory_cap = "auto"`.
pub fn startup_config_file() -> PathBuf {
    paths::xdg_base(paths::XdgKind::Config)
        .join("nfua")
        .join("startup")
        .join("config.json")
}

/// Read the session profile last applied by NFUA Startup (`"low-ram"`, `"full"`, etc.).
pub fn startup_profile() -> Option<String> {
    let raw = fs::read_to_string(startup_config_file()).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("profile")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

#[derive(Debug, Clone)]
pub struct MemoryCapState {
    pub on: bool,
    pub setting: String,
    pub profile: Option<String>,
    pub why: String,
}

impl MemoryCapState {
    pub fn evaluate(setting: &str) -> Self {
        let norm = match setting {
            "on" | "off" | "auto" => setting,
            _ => "auto",
        };
        let profile = if norm == "auto" {
            startup_profile()
        } else {
            None
        };
        let (on, why) = match norm {
            "on" => (true, "memory_cap is on".to_string()),
            "off" => (false, "memory_cap is off".to_string()),
            _ if profile.as_deref() == Some("low-ram") => (
                true,
                "the Low-RAM session profile is applied (NFUA Startup)".to_string(),
            ),
            _ => (
                false,
                format!(
                    "session profile {}",
                    profile.as_deref().unwrap_or("Full (none applied)")
                ),
            ),
        };
        Self {
            on,
            setting: norm.to_string(),
            profile,
            why,
        }
    }

    pub fn to_json(&self, watch_budget: usize) -> Value {
        let limits = if self.on {
            json!({
                "pool": 1,
                "content_workers": 1,
                "read_cache_kb": 2000,
                "mmap_mb": 0,
                "small_cache_kb": 1000,
                "write_cache_kb": 8000,
                "snippet_cache": 20,
                "calc_cache": 50,
                "path_cache": 1000,
            })
        } else {
            json!({
                "pool": 4,
                "content_workers": 4,
                "read_cache_kb": 16000,
                "mmap_mb": 256,
                "small_cache_kb": 8000,
                "write_cache_kb": 48000,
                "snippet_cache": 200,
                "calc_cache": 500,
                "path_cache": 5000,
            })
        };
        json!({
            "on": self.on,
            "setting": self.setting,
            "profile": self.profile,
            "why": self.why,
            "limits": limits,
            "watch_budget": watch_budget,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SearchPaths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub config_file: PathBuf,
    pub index_db: PathBuf,
    pub content_db: PathBuf,
    pub usage_db: PathBuf,
    pub status_file: PathBuf,
    pub socket: PathBuf,
    pub lock_file: PathBuf,
}

impl SearchPaths {
    pub fn resolve() -> Self {
        let config_dir = env_override("CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(APP));
        let cache_dir = env_override("CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::xdg_base(paths::XdgKind::Cache).join("nfua").join(APP));
        let data_dir = env_override("DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::xdg_base(paths::XdgKind::Data).join("nfua").join(APP));
        let runtime_dir = env_override("RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(paths::runtime_dir);
        let uid = paths::real_uid();

        let socket = env_override("SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime_dir.join(format!("{NAME}-{uid}.sock")));
        let lock_file = if env_override("SOCKET").is_some() {
            let s = socket.to_string_lossy();
            let stem = s.strip_suffix(".sock").unwrap_or(&s);
            PathBuf::from(format!("{stem}.lock"))
        } else {
            runtime_dir.join(format!("{NAME}-{uid}.lock"))
        };
        let status_file = runtime_dir.join(format!("{NAME}-{uid}.status.json"));

        Self {
            config_file: config_dir.join("config.json"),
            index_db: cache_dir.join("index.db"),
            content_db: cache_dir.join("content.db"),
            usage_db: data_dir.join("usage.json"),
            config_dir,
            cache_dir,
            data_dir,
            runtime_dir,
            status_file,
            socket,
            lock_file,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LocationOption {
    pub enabled: Option<bool>,
    pub content: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct SearchConfig {
    pub locations: Vec<String>,
    pub location_options: HashMap<String, LocationOption>,
    pub content_enabled: bool,
    pub content_network: bool,
    /// `network.index`: crawl locations on network filesystems at all (off unless set; an
    /// older config that only turned on `content.network` counts as opting in).
    pub index_network: Option<bool>,
    /// `network.probe_timeout_ms`: how long root selection waits for an opted-in share.
    pub network_probe_timeout_ms: u64,
    /// `memory_budget_mb`: override for the index byte budget (default derives from RAM).
    pub memory_budget_mb: Option<u64>,
    pub content_max_text_bytes: u64,
    pub content_max_doc_bytes: u64,
    pub content_max_words_bytes: usize,
    pub content_sniff_unknown_bytes: u64,
    pub content_timeout_s: u64,
    pub content_skip_private: bool,
    pub text_ext: HashSet<String>,
    pub exclude_names: Vec<String>,
    pub exclude_files: Vec<String>,
    pub exclude_paths: Vec<String>,
    pub skip_wine_prefixes: bool,
    pub skip_marked: bool,
    pub skip_browser_profiles: bool,
    pub index_hidden: bool,
    pub watch_enabled: bool,
    pub watch_max_watches: usize,
    pub watch_debounce_ms: u64,
    pub pause_fullscreen: bool,
    pub pause_cpu_percent: u8,
    pub per_group: usize,
    pub history: bool,
    pub short_query: usize,
    pub app_bonus: f64,
    pub setting_bonus: f64,
    pub web_enabled: bool,
    pub web_url: String,
    pub web_command: Vec<String>,
    pub top_apps: usize,
    pub recent: usize,
    pub memory_cap: String,
    pub cap_state: MemoryCapState,
    pub last_error: Option<String>,
}

const DEFAULT_TEXT_EXT: &[&str] = &[
    "txt", "md", "markdown", "rst", "log", "csv", "tsv", "json", "jsonl", "xml", "yml", "yaml",
    "toml", "ini", "cfg", "conf", "desktop", "service", "timer", "rules", "nfo", "srt", "vtt",
    "ass", "sub", "tex", "bib", "org", "adoc", "diff", "patch", "m3u", "m3u8", "cue", "url",
    "reg", "inf", "properties", "py", "pyw", "js", "mjs", "cjs", "ts", "tsx", "jsx", "c", "h",
    "cc", "cpp", "cxx", "hpp", "hh", "cs", "java", "kt", "go", "rs", "rb", "php", "pl", "pm",
    "lua", "sh", "bash", "zsh", "fish", "ps1", "bat", "cmd", "vbs", "sql", "r", "m", "swift",
    "dart", "scala", "hs", "ml", "clj", "ex", "exs", "erl", "asm", "s", "ino", "glsl", "hlsl",
    "vert", "frag", "css", "scss", "less", "html", "htm", "xhtml", "vue", "svelte", "svg", "qml",
    "ui", "cmake", "mk", "make", "gradle", "dockerfile", "tf", "nix", "el", "vim", "awk", "sed",
    "gd", "qss", "pro", "pri", "spec", "rc", "ahk", "au3", "nsi", "iss", "gitignore",
    "gitattributes", "editorconfig",
];

const DEFAULT_EXCLUDE_NAMES: &[&str] = &[
    ".git", ".svn", ".hg", ".bzr", "node_modules", "target", "__pycache__", ".cache", ".venv",
    "venv", ".tox", ".mypy_cache", ".pytest_cache", ".ruff_cache", ".gradle", ".m2", ".npm",
    ".yarn", ".pnpm-store", ".cargo", ".rustup", ".nuget", ".dotnet", "site-packages",
    ".ipynb_checkpoints", "Cache", "cache", "Caches", "Code Cache", "GPUCache", "ShaderCache",
    "GrShaderCache", "DawnCache", "CachedData", "Service Worker", "CacheStorage", "blob_storage",
    "IndexedDB", "Local Storage", "Session Storage", "Crashpad", "Crash Reports", "shadercache",
    "steamapps", "compatdata", ".nfua-overlay-incoming", ".nfua-overlay-rec-*", "$RECYCLE.BIN",
    "$Recycle.Bin", "System Volume Information", "lost+found", ".Trash", ".Trash-*", ".Trashes",
    ".thumbnails", ".fseventsd", ".Spotlight-V100", ".TemporaryItems", ".ssh", ".gnupg", ".pki",
    ".password-store", ".aws", ".azure", ".kube", ".docker", "keyrings", ".mozilla",
    ".thunderbird", "NFUA Backup",
];

const DEFAULT_EXCLUDE_FILES: &[&str] = &[
    "*.tmp", "*.temp", "*.swp", "*.swo", "*~", "~$*", ".~lock.*#", "*.crdownload", "*.part",
    "*.partial", "*.!qB", "*.pyc", "*.pyo", "*.o", "*.obj", "*.class", "desktop.ini", "Thumbs.db",
    "ehthumbs.db", ".DS_Store", "._*", "pagefile.sys", "swapfile.sys", "hiberfil.sys", "swapfile",
    ".directory", "core.[0-9]*", "*.dmp",
];

const DEFAULT_EXCLUDE_PATHS: &[&str] = &[
    "~/.steam", "~/.local/share/Steam", "~/.local/share/Trash", "~/.local/share/keyrings",
    "~/.local/share/icons", "~/.local/share/fonts", "~/.local/share/flatpak", "~/.local/lib",
    "~/.local/share/gvfs-metadata", "~/.local/share/recently-used.xbel*", "~/.local/state",
    "~/.local/share/nfua/clipboard", "~/.local/share/nfua/actioncenter",
    "~/.local/share/nfua/eventviewer", "~/.config/nfua/actioncenter",
    "~/.local/share/nfua/search", "~/.local/share/nfua/overlay", "~/.cache/nfua/overlay",
    "~/.config/nfua/search", "~/.cache/nfua/search", "~/.config/nfua/taskbar/calendars.json",
    "~/.config/nfua/startup/backups", "~/.local/share/xorg",
    "~/.local/share/user-session-migration", "~/.local/share/pki", "~/.config/pulse",
    "~/.config/dconf", "~/.config/ibus", "~/.config/procps", "~/.icons", "~/.themes", "~/.fonts",
    "~/.var/app/*/cache", "~/.var/app/*/.cache", "~/snap/*/common/.cache",
    "~/.config/google-chrome*", "~/.config/chromium*", "~/.config/BraveSoftware", "~/.config/Code",
    "~/.config/discord", "~/.config/obs-studio/logs", "~/.local/opt/ungoogled-chromium",
    "~/.config/homeassistant", "~/.config/gh", "~/.config/rclone", "~/.config/gcloud",
    "~/.config/op", "~/.config/keepassxc", "~/.config/Bitwarden*", "~/.config/sops", "~/.netrc",
    "~/.git-credentials", "~/.pgpass", "~/.npmrc", "~/.pypirc", "~/.Xauthority", "~/.ICEauthority",
    "~/.arduino15", "~/.nv", "~/.parsec", "~/.parsec-persistent", "~/.xsession-errors*",
    "~/.wget-hsts", "~/.bash_history", "~/.python_history", "~/.lesshst", "~/.viminfo",
    "~/.sudo_as_admin_successful", "{root}/bin", "{root}/boot", "{root}/dev", "{root}/etc",
    "{root}/lib", "{root}/lib32", "{root}/lib64", "{root}/libx32", "{root}/media", "{root}/mnt",
    "{root}/opt", "{root}/proc", "{root}/root", "{root}/run", "{root}/sbin", "{root}/snap",
    "{root}/srv", "{root}/sys", "{root}/tmp", "{root}/usr", "{root}/var",
];

fn merge_unique_strings(base: &[String], extra: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(base.len() + extra.len());
    let mut out = Vec::with_capacity(base.len() + extra.len());
    for item in base.iter().chain(extra.iter()) {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out
}

impl Default for SearchConfig {
    fn default() -> Self {
        let cap_state = MemoryCapState::evaluate("auto");
        let mut cfg = Self {
            locations: vec![
                "~".into(),
                "/run/media/{user}/*".into(),
                "/media/{user}/*".into(),
            ],
            location_options: HashMap::new(),
            content_enabled: true,
            content_network: false,
            index_network: None,
            network_probe_timeout_ms: 1500,
            memory_budget_mb: None,
            content_max_text_bytes: 1024 * 1024,
            content_max_doc_bytes: 25 * 1024 * 1024,
            content_max_words_bytes: 512 * 1024,
            content_sniff_unknown_bytes: 256 * 1024,
            content_timeout_s: 5,
            content_skip_private: true,
            text_ext: DEFAULT_TEXT_EXT.iter().map(|s| (*s).to_string()).collect(),
            exclude_names: DEFAULT_EXCLUDE_NAMES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            exclude_files: DEFAULT_EXCLUDE_FILES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            exclude_paths: DEFAULT_EXCLUDE_PATHS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            skip_wine_prefixes: true,
            skip_marked: true,
            skip_browser_profiles: true,
            index_hidden: true,
            watch_enabled: true,
            watch_max_watches: 300_000,
            watch_debounce_ms: 250,
            pause_fullscreen: true,
            pause_cpu_percent: 50,
            per_group: 5,
            history: true,
            short_query: 3,
            app_bonus: 30.0,
            setting_bonus: 20.0,
            web_enabled: true,
            web_url: "https://www.google.com/search?q={q}".into(),
            web_command: vec!["xdg-open".into()],
            top_apps: 6,
            recent: 8,
            memory_cap: "auto".into(),
            cap_state,
            last_error: None,
        };
        cfg.apply_cap_limits();
        cfg
    }
}

impl SearchConfig {
    fn apply_json(&mut self, data: &Value) {
        if let Some(arr) = data.get("locations").and_then(Value::as_array) {
            let locs: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            if !locs.is_empty() {
                self.locations = locs;
            }
        }
        if let Some(opts) = data.get("location_options").and_then(Value::as_object) {
            self.location_options.clear();
            for (k, v) in opts {
                if let Some(o) = v.as_object() {
                    self.location_options.insert(
                        k.clone(),
                        LocationOption {
                            enabled: o.get("enabled").and_then(Value::as_bool),
                            content: o.get("content").and_then(Value::as_bool),
                        },
                    );
                }
            }
        }
        if let Some(c) = data.get("content").and_then(Value::as_object) {
            if let Some(v) = c.get("enabled").and_then(Value::as_bool) {
                self.content_enabled = v;
            }
            if let Some(v) = c.get("network").and_then(Value::as_bool) {
                self.content_network = v;
            }
            if let Some(v) = c.get("max_text_kb").and_then(Value::as_u64) {
                self.content_max_text_bytes = v.saturating_mul(1024);
            } else if let Some(v) = c.get("max_text_mb").and_then(Value::as_u64) {
                self.content_max_text_bytes = v.saturating_mul(1024 * 1024);
            }
            if let Some(v) = c.get("max_doc_mb").and_then(Value::as_u64) {
                self.content_max_doc_bytes = v.saturating_mul(1024 * 1024);
            }
            if let Some(v) = c.get("timeout_s").and_then(Value::as_u64) {
                self.content_timeout_s = v.clamp(1, 30);
            }
            if let Some(v) = c.get("max_words_kb").and_then(Value::as_u64) {
                self.content_max_words_bytes = (v.saturating_mul(1024)) as usize;
            }
            if let Some(v) = c.get("sniff_unknown_kb").and_then(Value::as_u64) {
                self.content_sniff_unknown_bytes = v.saturating_mul(1024);
            }
            if let Some(v) = c.get("skip_private").and_then(Value::as_bool) {
                self.content_skip_private = v;
            }
            if let Some(arr) = c.get("text_ext").and_then(Value::as_array) {
                self.text_ext = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_ascii_lowercase())
                    .collect();
            }
        }
        if let Some(n) = data.get("network").and_then(Value::as_object) {
            if let Some(v) = n.get("index").and_then(Value::as_bool) {
                self.index_network = Some(v);
            }
            if let Some(v) = n.get("probe_timeout_ms").and_then(Value::as_u64) {
                self.network_probe_timeout_ms = v.clamp(100, 10_000);
            }
        }
        if let Some(v) = data.get("memory_budget_mb").and_then(Value::as_u64) {
            self.memory_budget_mb = Some(v);
        }
        if let Some(arr) = data.get("exclude_names").and_then(Value::as_array) {
            let user_list: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            self.exclude_names = merge_unique_strings(&self.exclude_names, &user_list);
        }
        if let Some(arr) = data.get("exclude_files").and_then(Value::as_array) {
            let user_list: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            self.exclude_files = merge_unique_strings(&self.exclude_files, &user_list);
        }
        if let Some(arr) = data.get("exclude_paths").and_then(Value::as_array) {
            let user_list: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            self.exclude_paths = merge_unique_strings(&self.exclude_paths, &user_list);
        }
        if let Some(v) = data.get("skip_wine_prefixes").and_then(Value::as_bool) {
            self.skip_wine_prefixes = v;
        }
        if let Some(v) = data.get("skip_marked").and_then(Value::as_bool) {
            self.skip_marked = v;
        }
        if let Some(v) = data.get("skip_browser_profiles").and_then(Value::as_bool) {
            self.skip_browser_profiles = v;
        }
        if let Some(v) = data.get("index_hidden").and_then(Value::as_bool) {
            self.index_hidden = v;
        }
        if let Some(w) = data.get("watch").and_then(Value::as_object) {
            if let Some(v) = w.get("enabled").and_then(Value::as_bool) {
                self.watch_enabled = v;
            }
            if let Some(v) = w.get("max_watches").and_then(Value::as_u64) {
                self.watch_max_watches = v as usize;
            }
            if let Some(v) = w.get("debounce_ms").and_then(Value::as_u64) {
                self.watch_debounce_ms = v;
            }
        }
        if let Some(r) = data.get("results").and_then(Value::as_object) {
            if let Some(v) = r.get("per_group").and_then(Value::as_u64) {
                self.per_group = (v as usize).clamp(1, 50);
            }
            if let Some(v) = r.get("history").and_then(Value::as_bool) {
                self.history = v;
            }
            if let Some(v) = r.get("short_query").and_then(Value::as_u64) {
                self.short_query = v as usize;
            }
            if let Some(v) = r.get("app_bonus").and_then(Value::as_f64) {
                self.app_bonus = v;
            }
            if let Some(v) = r.get("setting_bonus").and_then(Value::as_f64) {
                self.setting_bonus = v;
            }
        }
        if let Some(w) = data.get("web").and_then(Value::as_object) {
            if let Some(v) = w.get("enabled").and_then(Value::as_bool) {
                self.web_enabled = v;
            }
            if let Some(v) = w.get("url").and_then(Value::as_str) {
                self.web_url = v.to_string();
            }
            if let Some(arr) = w.get("command").and_then(Value::as_array) {
                let cmd: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect();
                if !cmd.is_empty() {
                    self.web_command = cmd;
                }
            }
        }
        if let Some(f) = data.get("flyout").and_then(Value::as_object) {
            if let Some(v) = f.get("top_apps").and_then(Value::as_u64) {
                self.top_apps = v as usize;
            }
            if let Some(v) = f.get("recent").and_then(Value::as_u64) {
                self.recent = v as usize;
            }
        }
        if let Some(p) = data.get("pause").and_then(Value::as_object) {
            if let Some(v) = p.get("fullscreen").and_then(Value::as_bool) {
                self.pause_fullscreen = v;
            }
            if let Some(v) = p.get("cpu_percent").and_then(|val| {
                val.as_u64()
                    .or_else(|| val.as_f64().map(|f| f.round().clamp(0.0, 100.0) as u64))
            }) {
                self.pause_cpu_percent = v.min(100) as u8;
            }
        }
        if let Some(m) = data.get("memory_cap").and_then(Value::as_str) {
            if matches!(m, "auto" | "on" | "off") {
                self.memory_cap = m.to_string();
            }
        }
        self.apply_cap_limits();
    }

    pub fn apply_cap_limits(&mut self) {
        self.cap_state = MemoryCapState::evaluate(&self.memory_cap);
        if self.cap_state.on {
            self.watch_max_watches = self.watch_max_watches.min(20_000);
            self.content_max_text_bytes = self.content_max_text_bytes.min(256 * 1024);
            self.content_max_words_bytes = self.content_max_words_bytes.min(128 * 1024);
        }
    }

    fn lastgood_path(path: &Path) -> PathBuf {
        let mut s = path.as_os_str().to_os_string();
        s.push(".lastgood");
        PathBuf::from(s)
    }

    /// Load `config.json` with `config.json.lastgood` fallback on parse errors (matching Python `Config.load`).
    pub fn load(path: &Path) -> Self {
        let mut cfg = Self::default();
        if !path.exists() {
            return cfg;
        }
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(v) if v.is_object() => {
                    cfg.apply_json(&v);
                    // Preserve good copy for crash/typo resilience (0600, refuse symlinks)
                    let lg = Self::lastgood_path(path);
                    let same = fs::symlink_metadata(&lg)
                        .is_ok_and(|m| m.file_type().is_file())
                        && fs::read_to_string(&lg).ok().as_deref() == Some(raw.as_str());
                    if !same {
                        let _ = config::atomic_write_private(&lg, &raw);
                    }
                    return cfg;
                }
                Ok(_) => {
                    cfg.last_error = Some(format!(
                        "{}: config.json must hold one {{ }} object",
                        path.display()
                    ));
                }
                Err(e) => {
                    cfg.last_error = Some(format!("{}: {e}", path.display()));
                }
            },
            Err(e) => {
                cfg.last_error = Some(format!("{}: {e}", path.display()));
            }
        }

        // Fall back to config.json.lastgood so exclusions and settings never vanish on a typo
        let lg = Self::lastgood_path(path);
        if fs::symlink_metadata(&lg).is_ok_and(|m| m.file_type().is_file()) {
            if let Ok(raw) = fs::read_to_string(&lg) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v.is_object() {
                        let err = cfg.last_error.take();
                        cfg.apply_json(&v);
                        cfg.last_error = err;
                    }
                }
            }
        }
        cfg
    }

    pub fn location_enabled(&self, path: &str) -> bool {
        self.location_options
            .get(path)
            .and_then(|o| o.enabled)
            .unwrap_or(true)
    }

    pub fn location_content(&self, path: &str, network: bool) -> bool {
        if !self.content_enabled {
            return false;
        }
        if let Some(c) = self.location_options.get(path).and_then(|o| o.content) {
            return c;
        }
        if network {
            self.content_network
        } else {
            true
        }
    }

    /// Network locations are crawled only after an explicit opt-in (`network.index`), or when
    /// an older config already asked for network content (`content.network`).
    pub fn network_roots_enabled(&self) -> bool {
        self.index_network.unwrap_or(self.content_network)
    }

    pub fn network_probe_timeout(&self) -> Duration {
        Duration::from_millis(self.network_probe_timeout_ms.clamp(100, 10_000))
    }

    /// Resolve configured `locations` into concrete enabled root directories using the live
    /// mount table. See [`SearchConfig::resolve_roots_with`].
    pub fn resolve_roots(&self) -> RootSelection {
        self.resolve_roots_with(&MountTable::load())
    }

    /// Resolve `locations` (with `~`, `{user}` and one trailing glob component) into roots.
    /// Every candidate is classified from the mount table before anything touches it:
    /// pseudo filesystems are rejected outright, network ones need the opt-in and are then
    /// probed on a detached helper thread with a deadline, so an offline share can never
    /// wedge the caller.
    pub fn resolve_roots_with(&self, table: &MountTable) -> RootSelection {
        let home = paths::home_dir();
        let user = env::var("USER").unwrap_or_default();
        let fence = fence_dirs();
        let net_ok = self.network_roots_enabled();
        let timeout = self.network_probe_timeout();
        let mut sel = RootSelection::default();
        let consider = |p: PathBuf, sel: &mut RootSelection| {
            let p_str = p.to_string_lossy().into_owned();
            if !self.location_enabled(&p_str)
                || sel.roots.iter().any(|r| r.path == p)
                || sel.skipped.iter().any(|(s, _)| *s == p_str)
            {
                return;
            }
            let (verdict, res) = root_verdict(&p, table, net_ok);
            // `res.path` is already symlink-resolved through local components only, so the
            // sandbox fence never needs a `canonicalize()` that could enter a share.
            if !fence.is_empty() && !fence.iter().any(|f| res.path.starts_with(f)) {
                return;
            }
            let why = match verdict {
                RootVerdict::Pseudo => Some("system filesystem"),
                RootVerdict::NetworkNotEnabled => Some("network location (network.index is off)"),
                RootVerdict::Local | RootVerdict::Network => None,
            };
            if let Some(why) = why {
                sel.skipped.push((p_str, why));
                return;
            }
            let network = verdict == RootVerdict::Network;
            match stat_root(&p, network, timeout) {
                Some((dev, mtime)) => sel.roots.push(RootSpec {
                    path: p,
                    fstype: res.fstype,
                    network,
                    dev,
                    mtime,
                }),
                None if network => sel.skipped.push((p_str, "network location did not answer")),
                None => {}
            }
        };
        for raw in &self.locations {
            let expanded = raw.replace("{user}", &user);
            let p = if expanded == "~" {
                home.clone()
            } else if let Some(rest) = expanded.strip_prefix("~/") {
                home.join(rest)
            } else {
                PathBuf::from(&expanded)
            };
            if !p.is_absolute() {
                continue;
            }
            let pat = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !has_glob_meta(pat) {
                consider(p, &mut sel);
                continue;
            }
            let Some(parent) = p.parent() else { continue };
            for name in list_dir_names(parent, table, net_ok, timeout) {
                if glob_match(pat, &name) {
                    consider(parent.join(name), &mut sel);
                }
            }
        }
        sel
    }

    pub fn effective_watch_budget(&self) -> usize {
        let kernel_max = fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(524_288);
        watch_budget_for(self.watch_max_watches, kernel_max, read_mem_total_kb())
    }

    /// One byte budget for everything the index holds at once: the published index, a rebuild
    /// in progress, snapshot reuse tables, and prepared live inserts.
    pub fn index_byte_budget(&self) -> usize {
        index_budget_for(self.cap_state.on, self.memory_budget_mb, read_mem_total_kb())
    }

    pub fn memory_cap_on(&self) -> bool {
        self.cap_state.on
    }

    pub fn snippet_cache_limit(&self) -> usize {
        if self.cap_state.on {
            20
        } else {
            200
        }
    }
}

/// A search location that passed mount classification and the existence probe.
#[derive(Debug, Clone)]
pub struct RootSpec {
    pub path: PathBuf,
    pub fstype: String,
    pub network: bool,
    pub dev: u64,
    pub mtime: i64,
}

/// Roots to crawl plus configured locations that were left out (and why).
#[derive(Debug, Clone, Default)]
pub struct RootSelection {
    pub roots: Vec<RootSpec>,
    pub skipped: Vec<(String, &'static str)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootVerdict {
    Local,
    Network,
    NetworkNotEnabled,
    Pseudo,
}

/// Classify a candidate root without touching any network or pseudo filesystem.
pub fn root_verdict(
    path: &Path,
    table: &MountTable,
    network_enabled: bool,
) -> (RootVerdict, crate::mounts::Resolved) {
    let res = safe_resolve(path, table);
    let pseudo_root = is_pseudo_path(&path.to_string_lossy())
        || is_pseudo_path(&res.path.to_string_lossy());
    let verdict = match res.class {
        _ if pseudo_root => RootVerdict::Pseudo,
        MountClass::Pseudo => RootVerdict::Pseudo,
        MountClass::Network if network_enabled => RootVerdict::Network,
        MountClass::Network => RootVerdict::NetworkNotEnabled,
        MountClass::Local => RootVerdict::Local,
    };
    (verdict, res)
}

/// `(dev, mtime)` of a root directory. The root itself must not be a symlink. Network roots
/// are stat'ed on a detached helper thread so an offline share only costs `timeout`.
fn stat_root(path: &Path, network: bool, timeout: Duration) -> Option<(u64, i64)> {
    let probe = |p: &Path| {
        fs::symlink_metadata(p)
            .ok()
            .filter(|m| m.file_type().is_dir())
            .map(|m| (m.dev(), m.mtime()))
    };
    if network {
        let owned = path.to_path_buf();
        run_with_timeout(timeout, move || probe(&owned)).flatten()
    } else {
        probe(path)
    }
}

/// Most names read from one location's parent folder while expanding a glob.
const MAX_GLOB_NAMES: usize = 4096;

/// Names in `dir` for glob expansion, with the same mount rules as roots.
fn list_dir_names(dir: &Path, table: &MountTable, net_ok: bool, timeout: Duration) -> Vec<String> {
    let read = |d: &Path| -> Vec<String> {
        let Ok(rd) = fs::read_dir(d) else {
            return Vec::new();
        };
        let mut names: Vec<String> = rd
            .flatten()
            .take(MAX_GLOB_NAMES)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    };
    match root_verdict(dir, table, net_ok).0 {
        RootVerdict::Local => read(dir),
        RootVerdict::Network => {
            let owned = dir.to_path_buf();
            run_with_timeout(timeout, move || read(&owned)).unwrap_or_default()
        }
        RootVerdict::NetworkNotEnabled | RootVerdict::Pseudo => Vec::new(),
    }
}

/// `MemTotal` from `/proc/meminfo` in KiB.
pub fn read_mem_total_kb() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    parse_mem_total_kb(&text)
}

fn parse_mem_total_kb(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|&kb| kb > 0)
}

/// Kernel memory one inotify watch costs (watch + fsnotify mark + the inode it pins).
const WATCH_KERNEL_BYTES: u64 = 2048;

/// How many inotify watches the indexer may hold: the configured maximum, at most half of the
/// per-user kernel limit (editors, file managers and browsers share it), and at most ~1 % of
/// RAM in kernel memory (4 GB -> ~20k watches, 16 GB -> ~80k, 64 GB -> ~320k).
pub fn watch_budget_for(cfg_max: usize, kernel_max: usize, mem_total_kb: Option<u64>) -> usize {
    let share = kernel_max / 2;
    let ram_cap = mem_total_kb
        .map(|kb| (kb.saturating_mul(1024) / 100 / WATCH_KERNEL_BYTES) as usize)
        .unwrap_or(usize::MAX);
    cfg_max.min(share).min(ram_cap)
}

const MIB: usize = 1 << 20;

/// Index byte budget: an explicit `memory_budget_mb`, else 1/32 of RAM (48-192 MiB) with the
/// memory cap on, or 1/8 of RAM (128 MiB - 1 GiB) without it.
pub fn index_budget_for(cap_on: bool, override_mb: Option<u64>, mem_total_kb: Option<u64>) -> usize {
    if let Some(mb) = override_mb {
        return (mb.clamp(16, 1 << 20) as usize).saturating_mul(MIB);
    }
    let (div, lo, hi, unknown) = if cap_on {
        (32, 48 * MIB, 192 * MIB, 96 * MIB)
    } else {
        (8, 128 * MIB, 1024 * MIB, 512 * MIB)
    };
    match mem_total_kb {
        Some(kb) => ((kb as usize).saturating_mul(1024) / div).clamp(lo, hi),
        None => unknown,
    }
}

/// Shell-style glob matcher supporting `*`, `?`, and `[...]` character classes (e.g. `[0-9]`).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_inner(&p, &t, false)
}

/// Path-level glob matcher where `*` and `?` do not cross `/` (matching Python `_path_glob`).
pub fn path_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_inner(&p, &t, true)
}

fn match_char_class(p: &[char], idx: usize, ch: char) -> Option<(bool, usize)> {
    let mut i = idx + 1;
    if i >= p.len() {
        return None;
    }
    let negated = p[i] == '!' || p[i] == '^';
    if negated {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            let lo = p[i];
            let hi = p[i + 2];
            if ch >= lo && ch <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if ch == p[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

fn glob_match_inner(p: &[char], t: &[char], slash_barrier: bool) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && p[pi] == '[' {
            if let Some((ok, next_pi)) = match_char_class(p, pi, t[ti]) {
                if ok && (!slash_barrier || t[ti] != '/') {
                    pi = next_pi;
                    ti += 1;
                    continue;
                }
            }
        }
        if pi < p.len() && ((p[pi] == '?' && (!slash_barrier || t[ti] != '/')) || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            if slash_barrier && t[star_t] == '/' {
                return false;
            }
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Compiled exclusion rules shared by the walker and inotify handler.
#[derive(Debug, Clone)]
pub struct Excluder {
    exact_names: HashSet<String>,
    glob_names: Vec<String>,
    exact_files: HashSet<String>,
    file_globs: Vec<String>,
    abs_paths: Vec<String>,
    home_rel_paths: Vec<String>,
    root_rel_paths: Vec<String>,
    own_dirs: Vec<String>,
    index_hidden: bool,
    /// Network and pseudo mount points: resolving their name already enters the foreign
    /// filesystem, so crawls skip them before any `lstat()`.
    blocked_mounts: HashSet<PathBuf>,
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

impl Excluder {
    pub fn from_config(cfg: &SearchConfig, spaths: &SearchPaths) -> Self {
        let home = paths::home_dir();
        let home_str = home.to_string_lossy();
        let mut exact_names = HashSet::new();
        let mut glob_names = Vec::new();
        for n in &cfg.exclude_names {
            if has_glob_meta(n) {
                glob_names.push(n.clone());
            } else {
                exact_names.insert(n.clone());
            }
        }
        let mut exact_files = HashSet::new();
        let mut file_globs = Vec::new();
        for f in &cfg.exclude_files {
            if has_glob_meta(f) {
                file_globs.push(f.clone());
            } else {
                exact_files.insert(f.clone());
            }
        }
        let mut abs_paths = Vec::new();
        let mut home_rel_paths = Vec::new();
        let mut root_rel_paths = Vec::new();
        for p in &cfg.exclude_paths {
            if let Some(rel) = p.strip_prefix("{root}/") {
                root_rel_paths.push(rel.trim_end_matches('/').to_string());
            } else if let Some(rest) = p.strip_prefix("~/") {
                let rel = rest.trim_end_matches('/');
                abs_paths.push(format!("{home_str}/{rel}"));
                if !rel.is_empty() {
                    home_rel_paths.push(rel.to_string());
                }
            } else if p == "~" {
                abs_paths.push(home_str.trim_end_matches('/').to_string());
            } else {
                abs_paths.push(p.trim_end_matches('/').to_string());
            }
        }
        // Own app dirs and taskbar private calendars are never indexed
        let xdg_cfg = paths::xdg_base(paths::XdgKind::Config);
        let own_dirs = vec![
            spaths.config_dir.to_string_lossy().trim_end_matches('/').into(),
            spaths.cache_dir.to_string_lossy().trim_end_matches('/').into(),
            spaths.data_dir.to_string_lossy().trim_end_matches('/').into(),
            xdg_cfg
                .join("nfua/taskbar/calendars.json")
                .to_string_lossy()
                .into_owned(),
        ];
        Self {
            exact_names,
            glob_names,
            exact_files,
            file_globs,
            abs_paths,
            home_rel_paths,
            root_rel_paths,
            own_dirs,
            index_hidden: cfg.index_hidden,
            blocked_mounts: MountTable::load().blocked_mountpoints(),
        }
    }

    /// `true` when `path` is the mount point of a network or pseudo filesystem.
    #[inline]
    pub fn is_blocked_mount(&self, path: &Path) -> bool {
        !self.blocked_mounts.is_empty() && self.blocked_mounts.contains(path)
    }

    #[cfg(test)]
    pub fn with_blocked_mounts(mut self, mounts: HashSet<PathBuf>) -> Self {
        self.blocked_mounts = mounts;
        self
    }

    pub fn skip_name(&self, name: &str, is_dir: bool) -> bool {
        if !self.index_hidden && name.starts_with('.') {
            return true;
        }
        if self.exact_names.contains(name) {
            return true;
        }
        if self.glob_names.iter().any(|g| glob_match(g, name)) {
            return true;
        }
        if !is_dir {
            if self.exact_files.contains(name) {
                return true;
            }
            if self.file_globs.iter().any(|g| glob_match(g, name)) {
                return true;
            }
        }
        false
    }

    pub fn skip_path(&self, full_path: &str, root_path: &str) -> bool {
        let norm = full_path.trim_end_matches('/');
        for own in &self.own_dirs {
            if norm == own || norm.starts_with(&format!("{own}/")) {
                return true;
            }
        }
        for pat in &self.abs_paths {
            if has_glob_meta(pat) {
                if path_glob_match(pat, norm) {
                    return true;
                }
            } else if norm == pat || norm.starts_with(&format!("{pat}/")) {
                return true;
            }
        }
        let home_str = paths::home_dir().to_string_lossy().into_owned();
        let root_norm = root_path.trim_end_matches('/');
        if root_norm != home_str.trim_end_matches('/') {
            if let Some(rel) = norm
                .strip_prefix(root_norm)
                .and_then(|s| s.strip_prefix('/'))
            {
                for rp in &self.root_rel_paths {
                    if has_glob_meta(rp) {
                        if path_glob_match(rp, rel) {
                            return true;
                        }
                    } else if rel == rp || rel.starts_with(&format!("{rp}/")) {
                        return true;
                    }
                }
            }
            // Match `$HOME`-relative secret subpaths inside any `/home/` backup subtree
            // (e.g. removable drive snapshot `<mount>/.../home/.config/nfua/actioncenter/...`).
            let mut search = norm;
            while let Some(idx) = search.find("/home/") {
                let after = &search[idx + "/home/".len()..];
                for hp in &self.home_rel_paths {
                    if has_glob_meta(hp) {
                        if path_glob_match(hp, after) {
                            return true;
                        }
                    } else if after == hp || after.starts_with(&format!("{hp}/")) {
                        return true;
                    }
                }
                search = after;
            }
        }
        false
    }
}

/// Classify a file by its extension into `K_*` categories matching `nfua-search/extract.py`.
pub fn classify_kind(name: &str, is_dir: bool) -> u8 {
    if is_dir {
        return K_FOLDER;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return K_OTHER;
    };
    if ext.is_empty() {
        return K_OTHER;
    }
    match ext.to_ascii_lowercase().as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" | "svg"
        | "heic" | "heif" | "avif" | "jfif" | "jxl" | "psd" | "raw" | "cr2" | "cr3" | "nef"
        | "arw" | "dng" | "orf" | "rw2" | "xcf" | "tga" | "exr" | "qoi" | "jp2" | "apng" => {
            K_PICTURE
        }
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "ts"
        | "m2ts" | "mts" | "3gp" | "vob" | "ogv" | "divx" | "rm" | "rmvb" | "asf" | "f4v" => {
            K_VIDEO
        }
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "wma" | "opus" | "aiff" | "aif"
        | "mid" | "midi" | "ape" | "wv" | "mka" | "ac3" | "dts" | "amr" => K_MUSIC,
        "pdf" | "doc" | "docx" | "docm" | "dot" | "dotx" | "odt" | "ott" | "rtf" | "txt"
        | "md" | "markdown" | "rst" | "tex" | "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" | "csv"
        | "tsv" | "ppt" | "pptx" | "pps" | "ppsx" | "odp" | "epub" | "fb2" | "djvu" | "djv"
        | "mobi" | "azw" | "azw3" | "xps" | "oxps" | "chm" | "one" | "pages" | "numbers"
        | "org" | "adoc" | "odg" | "vsd" | "vsdx" | "pub" | "msg" | "eml" | "html" | "htm"
        | "mht" | "mhtml" => K_DOC,
        "py" | "pyw" | "js" | "mjs" | "cjs" | "tsx" | "jsx" | "c" | "h" | "cc" | "cpp" | "cxx"
        | "hpp" | "hh" | "cs" | "java" | "kt" | "go" | "rs" | "rb" | "php" | "pl" | "pm"
        | "lua" | "bash" | "zsh" | "fish" | "vbs" | "sql" | "r" | "swift" | "dart" | "scala"
        | "hs" | "ml" | "clj" | "ex" | "exs" | "erl" | "asm" | "ino" | "glsl" | "hlsl" | "css"
        | "scss" | "less" | "vue" | "svelte" | "qml" | "cmake" | "mk" | "gradle" | "tf" | "nix"
        | "el" | "vim" | "gd" | "qss" | "ipynb" | "patch" | "diff" | "ahk" | "au3" | "nsi"
        | "iss" | "sh" | "ps1" | "bat" | "cmd" | "json" | "jsonl" | "xml" | "yml" | "yaml"
        | "ini" | "cfg" | "conf" | "toml" | "srt" | "log" | "nfo" | "reg" | "service"
        | "timer" | "rules" | "m3u" | "m3u8" | "cue" => K_CODE,
        "exe" | "msi" | "appimage" | "run" | "com" | "scr" | "desktop" | "lnk" => K_PROGRAM,
        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "zst" | "tgz" | "tbz2" | "txz"
        | "iso" | "img" | "cab" | "lz" | "lzma" | "lz4" | "deb" | "rpm" | "apk" | "jar"
        | "war" | "dmg" | "vhd" | "vhdx" | "vdi" | "vmdk" | "qcow2" => K_ARCHIVE,
        _ => K_OTHER,
    }
}

pub fn is_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        "exe" | "dll" | "so" | "sys" | "bin" | "dat" | "db" | "sqlite" | "sqlite3" | "pak"
            | "vpk" | "wad" | "ttf" | "otf" | "woff" | "woff2" | "pyc" | "class" | "o" | "a"
            | "lib" | "msi" | "appimage" | "torrent" | "blend" | "fbx" | "unity3d" | "assets"
            | "bundle" | "idx" | "pack" | "mo" | "gmo" | "nib" | "icns" | "cur" | "ani" | "pdb"
            | "ilk" | "dmp" | "sav" | "rom" | "nes" | "gba" | "ldb" | "sst" | "wal" | "shm"
            | "journal" | "lnk" | "xbel"
    )
}

const SECRET_WORDS: &[&str] = &[
    "password", "passwords", "passwd", "passwort", "pwd", "pwds", "secret", "secrets",
    "credential", "credentials", "creds", "token", "tokens", "apikey", "apikeys", "key", "keys",
    "keyfile", "privatekey", "privkey", "serials", "wallet", "wallets", "mnemonic", "2fa", "otp",
    "totp", "htpasswd", "netrc", "pgpass", "keystore", "keyring", "keyrings", "autounlock",
    "пароль", "паролі", "пароли", "ключ", "ключі", "ключи", "секрет", "токен", "гаманець",
    "кошелек",
];

const SECRET_EXT: &[&str] = &[
    "pem", "key", "p12", "pfx", "p8", "jks", "keystore", "kdbx", "kdb", "gpg", "pgp", "asc",
    "ovpn", "ppk", "wallet", "keyring", "agekey", "age", "token", "secret", "secrets", "der",
    "p7b", "pk8", "jwk", "jwks", "rdp", "kwallet", "psafe3", "1pif", "opvault", "enc", "vault",
    "htpasswd", "pkcs12",
];

/// Heuristic for secret-looking filenames whose content should never be indexed (matching `extract.py`).
pub fn is_secret_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | "id_rsa.pub"
            | "id_dsa.pub"
            | "id_ecdsa.pub"
            | "id_ed25519.pub"
            | "authorized_keys"
            | "known_hosts"
            | "wallet.dat"
            | ".env"
            | ".envrc"
            | ".netrc"
            | ".pgpass"
            | ".git-credentials"
            | ".npmrc"
            | ".pypirc"
            | ".htpasswd"
            | ".my.cnf"
            | "credentials"
            | "credentials.json"
            | "credentials.yml"
            | "credentials.yaml"
            | "credentials.xml"
            | "credentials.txt"
            | "secret.json"
            | "secrets.json"
            | "secret.yml"
            | "secrets.yml"
            | "secret.yaml"
            | "secrets.yaml"
            | "secret.toml"
            | "secrets.toml"
            | "secret.txt"
            | "secrets.txt"
            | "secret.env"
            | "secrets.env"
            | "logins.json"
            | "key3.db"
            | "key4.db"
            | "cert9.db"
            | "login data"
            | "cookies"
            | "cookies.sqlite"
            | "cookies.txt"
            | "web data"
            | "rclone.conf"
            | ".s3cfg"
            | ".boto"
            | "master.passwd"
            | "token"
            | "seed.txt"
            | "shadow"
            | "gshadow"
    ) || low.starts_with(".env.")
        || low.starts_with(".envrc.")
        || low.ends_with(".env")
        || low.starts_with("client_secret")
        || low.starts_with("service_account")
        || low.starts_with("service-account")
        || low.ends_with("_rsa")
        || low.ends_with("_ed25519")
        || low.ends_with("_ecdsa")
        || low.ends_with("_dsa")
    {
        return true;
    }
    if let Some((_, ext)) = low.rsplit_once('.') {
        if SECRET_EXT.contains(&ext) {
            return true;
        }
    }
    let words = split_words(name);
    if words.iter().any(|w| SECRET_WORDS.contains(&w.as_str())) {
        return true;
    }
    let has_any = |set: &[&str]| words.iter().any(|w| set.contains(&w.as_str()));
    let pairs: &[(&[&str], &[&str])] = &[
        (
            &["recovery", "backup", "rescue", "restore"],
            &["code", "codes", "key", "keys", "phrase", "words"],
        ),
        (
            &[
                "api", "access", "auth", "private", "license", "licence", "product", "activation",
                "ssh", "gpg", "pgp", "encryption", "signing", "master",
            ],
            &["key", "keys", "token", "tokens", "secret"],
        ),
        (&["client", "service"], &["secret", "account"]),
        (&["seed", "seeds"], &["phrase", "words", "backup"]),
        (&["login", "logins"], &["data", "info", "details"]),
    ];
    pairs.iter().any(|(a, b)| has_any(a) && has_any(b))
}

fn contains_private_key_block(text: &str) -> bool {
    let check = |s: &str| {
        s.contains("-----BEGIN ")
            && (s.contains("PRIVATE KEY-----")
                || s.contains("PGP MESSAGE-----")
                || s.contains("PGP PRIVATE KEY BLOCK-----")
                || s.contains("CERTIFICATE REQUEST-----")
                || s.contains("ENCRYPTED"))
            || s.contains("PuTTY-User-Key-File-")
            || s.starts_with("$ANSIBLE_VAULT;")
            || s.starts_with("age-encryption.org/")
    };
    let head_end = text.floor_char_boundary(text.len().min(20_000));
    if check(&text[..head_end]) {
        return true;
    }
    if text.len() > 20_000 {
        let tail_start = text.ceil_char_boundary(text.len().saturating_sub(4_000));
        if check(&text[tail_start..]) {
            return true;
        }
    }
    false
}

fn is_token_shape(tok: &str) -> bool {
    if tok.len() >= 24 {
        let is_xox = tok.starts_with("xox")
            && matches!(tok.as_bytes().get(3), Some(b'b' | b'p' | b'a' | b'o' | b's' | b'r'))
            && tok.as_bytes().get(4) == Some(&b'-');
        let known_prefixes = [
            "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "sk-ant-", "sk-proj-", "sk-",
            "AKIA", "ASIA", "AIza", "ya29.", "glpat-", "hf_", "npm_", "pypi-", "dop_v1_", "SG.",
            "eyJ",
        ];
        if is_xox || known_prefixes.iter().any(|p| tok.starts_with(p)) {
            return true;
        }
    }
    // Long hex string >= 32 chars
    if tok.len() >= 32 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    // Long mixed-class base64-like secret >= 40 chars
    if tok.len() >= 40
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'-' | b'='))
    {
        let has_d = tok.bytes().any(|b| b.is_ascii_digit());
        let has_l = tok.bytes().any(|b| b.is_ascii_lowercase());
        let has_u = tok.bytes().any(|b| b.is_ascii_uppercase());
        if has_d && has_l && has_u {
            return true;
        }
    }
    false
}

/// Scrub private keys, API tokens, URL credentials, and `password = ...` values from text.
/// Returns `None` if the entire document is a private key block (matching `extract.py::scrub`).
pub fn scrub_content(text: &str) -> Option<String> {
    if contains_private_key_block(text) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let low = line.to_lowercase();
        let assign_words = line
            .find(['=', ':'])
            .map(|pos| split_words(&line[..pos]))
            .unwrap_or_default();
        let has_secret_assign = (low.contains("password")
            || low.contains("passwd")
            || low.contains("passphrase")
            || low.contains("api_key")
            || low.contains("apikey")
            || low.contains("api-key")
            || low.contains("client_secret")
            || low.contains("private_key")
            || low.contains("access_key")
            || low.contains("db_pass")
            || low.contains("mysql_pwd")
            || low.contains("secret")
            || low.contains("token")
            || low.contains("authorization")
            || low.contains("bearer")
            || low.contains("пароль")
            || assign_words.iter().any(|w| {
                matches!(
                    w.as_str(),
                    "pass" | "pwd" | "passwd" | "password" | "passphrase" | "secret" | "token"
                        | "apikey" | "credential" | "credentials" | "creds"
                )
            }))
            && (line.contains('=') || line.contains(':'));

        if has_secret_assign {
            // Keep key label, redact value after first '=' or ':'
            if let Some(pos) = line.find(['=', ':']) {
                out.push_str(&line[..=pos]);
                out.push('\n');
                continue;
            }
        }

        for word in line.split_whitespace() {
            // Strip scheme://user:pass@host -> scheme://host
            if let Some(scheme_pos) = word.find("://") {
                let after = &word[scheme_pos + 3..];
                if let Some(at_pos) = after.find('@') {
                    if after[..at_pos].contains(':') {
                        out.push_str(&word[..scheme_pos + 3]);
                        out.push_str(&after[at_pos + 1..]);
                        out.push(' ');
                        continue;
                    }
                }
            }
            let stripped = word.trim_matches(|c: char| {
                matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}')
            });
            if is_token_shape(stripped) {
                out.push(' ');
            } else {
                out.push_str(word);
                out.push(' ');
            }
        }
        out.push('\n');
    }
    Some(out)
}

/// Strip simple HTML/XML tags and decode basic entities for `.html`/`.htm`/`.xhtml` content.
pub fn strip_markup(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_and_classification() {
        assert!(glob_match("*.tmp", "foo.tmp"));
        assert!(!glob_match("*.tmp", "foo.txt"));
        assert!(glob_match(".Trash-*", ".Trash-1000"));
        assert!(glob_match("core.[0-9]*", "core.12345"));
        assert!(!glob_match("core.[0-9]*", "core.abc"));
        assert!(path_glob_match("/a/*/c", "/a/b/c"));
        assert!(!path_glob_match("/a/*/c", "/a/b/d/c"));
        assert_eq!(classify_kind("report.pdf", false), K_DOC);
        assert_eq!(classify_kind("page.html", false), K_DOC);
        assert_eq!(classify_kind("photo.png", false), K_PICTURE);
        assert_eq!(classify_kind("main.rs", false), K_CODE);
        assert_eq!(classify_kind("docs", true), K_FOLDER);
        assert!(is_secret_name("id_ed25519"));
        assert!(is_secret_name("server.pem"));
        assert!(is_secret_name("мої_паролі.txt"));
        assert!(is_secret_name("recovery_codes.txt"));
        assert!(is_secret_name(".envrc"));
        assert!(is_secret_name("prod.env"));
        assert!(is_secret_name(".env.production"));
        assert!(!is_secret_name("notes.txt"));
    }

    #[test]
    fn test_secret_scrubbing_and_lastgood() {
        assert!(scrub_content("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n").is_none());
        let scrubbed = scrub_content(
            "Normal text\npassword = supersecret123\nDB_PASS=dbsecret99\nMYSQL_PWD=mysqlsecret88\nghp_1234567890abcdef1234567890abcdef1234\n",
        )
        .expect("normal doc");
        assert!(scrubbed.contains("Normal text"));
        assert!(!scrubbed.contains("supersecret123"));
        assert!(!scrubbed.contains("dbsecret99"));
        assert!(!scrubbed.contains("mysqlsecret88"));
        assert!(!scrubbed.contains("ghp_1234567890"));

        // Corrupt config.json falls back to .lastgood
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-cfg-lg-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let cfg_file = dir.join("config.json");
        let _ = fs::write(&cfg_file, r#"{"results":{"per_group":9},"exclude_names":["custom_skip"]}"#);
        let c1 = SearchConfig::load(&cfg_file);
        assert_eq!(c1.per_group, 9);
        assert!(c1.exclude_names.iter().any(|n| n == "custom_skip"));
        assert!(c1.exclude_names.iter().any(|n| n == ".git"));
        assert!(c1.last_error.is_none());

        // Now corrupt config.json
        let _ = fs::write(&cfg_file, "{ broken json !!!");
        let c2 = SearchConfig::load(&cfg_file);
        assert!(c2.last_error.is_some());
        assert_eq!(c2.per_group, 9);
        assert!(c2.exclude_names.iter().any(|n| n == "custom_skip"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_backup_dir_and_home_subtree_secret_exclusions() {
        let cfg = SearchConfig::default();
        let spaths = SearchPaths::resolve();
        let ex = Excluder::from_config(&cfg, &spaths);
        assert!(ex.skip_name("NFUA Backup", true));
        let home = paths::home_dir().to_string_lossy().into_owned();
        assert!(ex.skip_path(&format!("{home}/.config/nfua/actioncenter/home-assistant.json"), &home));
        assert!(ex.skip_path(&format!("{home}/.local/share/nfua/eventviewer/events.db"), &home));
        // Inside an external drive backup snapshot under `/home/...`
        let usb = "/run/media/user/USB";
        assert!(ex.skip_path(
            "/run/media/user/USB/snap-2026/home/.config/nfua/actioncenter/home-assistant.json",
            usb
        ));
        assert!(ex.skip_path(
            "/run/media/user/USB/snap-2026/home/.config/nfua/taskbar/calendars.json",
            usb
        ));
        assert!(ex.skip_path(
            "/run/media/user/USB/snap-2026/home/.local/share/nfua/eventviewer/cache.db",
            usb
        ));
        assert!(!ex.skip_path("/run/media/user/USB/snap-2026/home/Documents/report.txt", usb));
    }

    #[test]
    fn test_root_selection_rejects_pseudo_and_gates_network_roots() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-roots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["local", "share", "fakeproc", "media/USB", "media/NAS"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(dir.join("share"), dir.join("link_to_share")).unwrap();
        let d = dir.to_string_lossy().into_owned();
        // Synthetic mount table: `share` and `media/NAS` are network, `fakeproc` is procfs.
        let table = MountTable::parse(&format!(
            "1 0 8:1 / / rw - ext4 /dev/root rw\n\
             2 1 0:40 / {d}/share rw - cifs //h/s rw\n\
             3 1 0:41 / {d}/fakeproc rw - proc proc rw\n\
             4 1 0:42 / {d}/media/NAS rw - nfs4 h:/x rw\n"
        ));
        let mut cfg = SearchConfig {
            locations: vec![
                format!("{d}/local"),
                format!("{d}/share"),
                format!("{d}/link_to_share"),
                format!("{d}/fakeproc"),
                "/proc".into(),
                "/sys/kernel".into(),
                "/run".into(),
                format!("{d}/media/*"),
                format!("{d}/missing"),
            ],
            ..SearchConfig::default()
        };
        assert!(!cfg.network_roots_enabled());
        let sel = cfg.resolve_roots_with(&table);
        let roots: Vec<String> = sel.roots.iter().map(|r| r.path.to_string_lossy().into_owned()).collect();
        assert_eq!(roots, vec![format!("{d}/local"), format!("{d}/media/USB")]);
        assert!(sel.roots.iter().all(|r| !r.network));
        let skipped = |p: &str| sel.skipped.iter().find(|(s, _)| s == p).map(|(_, why)| *why);
        assert_eq!(skipped(&format!("{d}/share")), Some("network location (network.index is off)"));
        assert_eq!(skipped(&format!("{d}/link_to_share")), Some("network location (network.index is off)"));
        assert_eq!(skipped(&format!("{d}/media/NAS")), Some("network location (network.index is off)"));
        assert_eq!(skipped(&format!("{d}/fakeproc")), Some("system filesystem"));
        assert_eq!(skipped("/proc"), Some("system filesystem"));
        assert_eq!(skipped("/sys/kernel"), Some("system filesystem"));
        assert_eq!(skipped("/run"), Some("system filesystem"));
        assert_eq!(skipped(&format!("{d}/missing")), None);

        // Opt in: the share becomes a network root (probed on a helper thread); the symlink
        // to it stays out because a root itself must not be a symlink.
        cfg.apply_json(&json!({"network": {"index": true, "probe_timeout_ms": 2000}}));
        assert!(cfg.network_roots_enabled());
        let sel = cfg.resolve_roots_with(&table);
        let share = sel.roots.iter().find(|r| r.path == dir.join("share")).expect("share root");
        assert!(share.network);
        assert_eq!(share.fstype, "cifs");
        assert!(sel.roots.iter().any(|r| r.path == dir.join("media/NAS") && r.network));
        assert!(!sel.roots.iter().any(|r| r.path == dir.join("link_to_share")));
        assert!(!sel.roots.iter().any(|r| r.path == dir.join("fakeproc")));

        // An older config that asked for network content counts as the opt-in.
        let legacy = SearchConfig {
            content_network: true,
            ..SearchConfig::default()
        };
        assert!(legacy.network_roots_enabled());
        let mut explicit_off = legacy.clone();
        explicit_off.apply_json(&json!({"network": {"index": false}}));
        assert!(!explicit_off.network_roots_enabled());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_watch_and_index_budgets_scale_with_ram() {
        assert_eq!(parse_mem_total_kb("MemTotal:        3906250 kB\nMemFree: 1 kB\n"), Some(3_906_250));
        assert_eq!(parse_mem_total_kb("nothing here"), None);

        // 4 GB laptop: ~19.5k watches, far below the old min(300k, 80 % of the kernel limit).
        let small = watch_budget_for(300_000, 524_288, Some(3_906_250));
        assert!((15_000..=20_000).contains(&small), "small={small}");
        // 64 GB desktop: the per-user share (half of the kernel limit) is the cap.
        assert_eq!(watch_budget_for(300_000, 560_121, Some(65_764_128)), 280_060);
        // Low kernel limit always leaves half for other programs.
        assert_eq!(watch_budget_for(300_000, 8192, Some(65_764_128)), 4096);
        // Explicit smaller setting wins; unknown RAM falls back to the other caps.
        assert_eq!(watch_budget_for(1000, 524_288, None), 1000);

        assert_eq!(index_budget_for(true, None, Some(3_906_250)), 3_906_250 * 1024 / 32);
        assert_eq!(index_budget_for(true, None, Some(65_764_128)), 192 * MIB);
        assert_eq!(index_budget_for(true, None, Some(512_000)), 48 * MIB);
        assert_eq!(index_budget_for(false, None, Some(65_764_128)), 1024 * MIB);
        assert_eq!(index_budget_for(false, None, Some(3_906_250)), 3_906_250 * 1024 / 8);
        assert_eq!(index_budget_for(false, None, None), 512 * MIB);
        assert_eq!(index_budget_for(false, Some(64), Some(65_764_128)), 64 * MIB);
        assert_eq!(index_budget_for(true, Some(1), None), 16 * MIB);

        let mut cfg = SearchConfig::default();
        cfg.apply_json(&json!({"memory_budget_mb": 80}));
        assert_eq!(cfg.index_byte_budget(), 80 * MIB);
    }

    #[test]
    fn test_pause_policy_defaults_and_json_parsing() {
        let def = SearchConfig::default();
        assert!(def.pause_fullscreen);
        assert_eq!(def.pause_cpu_percent, 50);

        let mut cfg = SearchConfig::default();
        cfg.apply_json(&serde_json::json!({
            "pause": {
                "fullscreen": false,
                "cpu_percent": 75
            }
        }));
        assert!(!cfg.pause_fullscreen);
        assert_eq!(cfg.pause_cpu_percent, 75);

        // Values above 100 clamp cleanly to 100; 0 disables CPU threshold pause.
        cfg.apply_json(&serde_json::json!({"pause": {"cpu_percent": 250}}));
        assert_eq!(cfg.pause_cpu_percent, 100);
        cfg.apply_json(&serde_json::json!({"pause": {"cpu_percent": 0}}));
        assert_eq!(cfg.pause_cpu_percent, 0);
    }
}
