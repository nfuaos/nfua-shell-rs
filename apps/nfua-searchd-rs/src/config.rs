//! Configuration, paths, memory-cap detection, file-kind classification,
//! secret detection/scrubbing, and glob exclusion engine mirroring `nfua-search/config.py`
//! and `nfua-search/extract.py`.

use crate::textutil::split_words;
use nfua_common_rs::{config, paths};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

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

pub fn inside_fence(path: &Path, fence: &[PathBuf]) -> bool {
    if fence.is_empty() {
        return true;
    }
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    fence.iter().any(|f| real == *f || real.starts_with(f))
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
    ".thunderbird",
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

const NETWORK_FS: &[&str] = &[
    "cifs", "smb3", "smbfs", "nfs", "nfs4", "sshfs", "fuse.sshfs", "fuse.rclone", "davfs",
    "fuse.davfs2", "ncpfs", "afs", "9p", "ceph", "glusterfs", "fuse.gvfsd-fuse", "curlftpfs",
    "fuse.curlftpfs",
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
                    // Preserve good copy for crash/typo resilience
                    let lg = Self::lastgood_path(path);
                    let same = fs::read_to_string(&lg).ok().as_deref() == Some(raw.as_str());
                    if !same {
                        let _ = config::atomic_write_text(&lg, &raw);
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
        if let Ok(raw) = fs::read_to_string(&lg) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.is_object() {
                    let err = cfg.last_error.take();
                    cfg.apply_json(&v);
                    cfg.last_error = err;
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

    /// Resolve configured `locations` globs into concrete existing enabled root directories.
    pub fn resolve_roots(&self) -> Vec<PathBuf> {
        let home = paths::home_dir();
        let user = env::var("USER").unwrap_or_default();
        let fence = fence_dirs();
        let mut out = Vec::new();
        for raw in &self.locations {
            let expanded = raw.replace("{user}", &user);
            let p = if expanded == "~" {
                home.clone()
            } else if let Some(rest) = expanded.strip_prefix("~/") {
                home.join(rest)
            } else {
                PathBuf::from(&expanded)
            };
            let s = p.to_string_lossy();
            if s.contains('*') || s.contains('?') || s.contains('[') {
                if let (Some(parent), Some(pat)) =
                    (p.parent(), p.file_name().and_then(|n| n.to_str()))
                {
                    if let Ok(entries) = fs::read_dir(parent) {
                        let mut matches: Vec<PathBuf> = entries
                            .flatten()
                            .map(|e| e.path())
                            .filter(|ep| {
                                ep.is_dir()
                                    && ep
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .map(|nm| glob_match(pat, nm))
                                        .unwrap_or(false)
                            })
                            .collect();
                        matches.sort();
                        for ep in matches {
                            let ep_str = ep.to_string_lossy();
                            if inside_fence(&ep, &fence)
                                && self.location_enabled(&ep_str)
                                && !out.contains(&ep)
                            {
                                out.push(ep);
                            }
                        }
                    }
                }
            } else if p.is_dir() && inside_fence(&p, &fence) {
                let p_str = p.to_string_lossy();
                if self.location_enabled(&p_str) && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }

    pub fn effective_watch_budget(&self) -> usize {
        let kernel_max = fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(524_288);
        self.watch_max_watches.min((kernel_max * 4) / 5)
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

/// Detect `(fstype, is_network)` for `path` from `/proc/self/mountinfo` (best-effort).
pub fn detect_mount_info(path: &Path) -> (String, bool) {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let target = real.to_string_lossy();
    let Ok(raw) = fs::read_to_string("/proc/self/mountinfo") else {
        return (String::new(), false);
    };
    let mut best_len = 0usize;
    let mut best_fs = String::new();
    for line in raw.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lfields: Vec<&str> = left.split_whitespace().collect();
        let rfields: Vec<&str> = right.split_whitespace().collect();
        if lfields.len() < 5 || rfields.is_empty() {
            continue;
        }
        let mp = lfields[4].replace("\\040", " ");
        let matches = if mp == "/" {
            target.starts_with('/')
        } else {
            target == mp || target.starts_with(&format!("{mp}/"))
        };
        if matches && mp.len() >= best_len {
            best_len = mp.len();
            best_fs = rfields[0].to_string();
        }
    }
    let is_net = NETWORK_FS.contains(&best_fs.as_str());
    (best_fs, is_net)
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
    root_rel_paths: Vec<String>,
    own_dirs: Vec<String>,
    index_hidden: bool,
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
        let mut root_rel_paths = Vec::new();
        for p in &cfg.exclude_paths {
            if let Some(rel) = p.strip_prefix("{root}/") {
                root_rel_paths.push(rel.trim_end_matches('/').to_string());
            } else if let Some(rest) = p.strip_prefix("~/") {
                abs_paths.push(format!("{home_str}/{}", rest.trim_end_matches('/')));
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
            root_rel_paths,
            own_dirs,
            index_hidden: cfg.index_hidden,
        }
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
        let has_secret_assign = (low.contains("password")
            || low.contains("passwd")
            || low.contains("passphrase")
            || low.contains("api_key")
            || low.contains("apikey")
            || low.contains("api-key")
            || low.contains("client_secret")
            || low.contains("private_key")
            || low.contains("access_key")
            || low.contains("secret")
            || low.contains("token")
            || low.contains("authorization")
            || low.contains("bearer")
            || low.contains("пароль"))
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
        assert!(!is_secret_name("notes.txt"));
    }

    #[test]
    fn test_secret_scrubbing_and_lastgood() {
        assert!(scrub_content("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n").is_none());
        let scrubbed = scrub_content(
            "Normal text\npassword = supersecret123\nghp_1234567890abcdef1234567890abcdef1234\n",
        )
        .expect("normal doc");
        assert!(scrubbed.contains("Normal text"));
        assert!(!scrubbed.contains("supersecret123"));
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
}
