#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Configuration and path handling for trowser.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use thiserror::Error;

/// Environment variable that points at an explicit config file.
pub const TROWSER_CONFIG_ENV: &str = "TROWSER_CONFIG";
/// Environment variable that overrides the config directory.
pub const TROWSER_CONFIG_DIR_ENV: &str = "TROWSER_CONFIG_DIR";
/// Environment variable that overrides the runtime directory.
pub const TROWSER_RUNTIME_DIR_ENV: &str = "TROWSER_RUNTIME_DIR";
/// Environment variable that selects an isolated runtime name.
pub const TROWSER_RUNTIME_NAME_ENV: &str = "TROWSER_RUNTIME_NAME";
/// Environment variable that overrides the data directory.
pub const TROWSER_DATA_DIR_ENV: &str = "TROWSER_DATA_DIR";
/// Environment variable that overrides the state directory.
pub const TROWSER_STATE_DIR_ENV: &str = "TROWSER_STATE_DIR";
/// Environment variable that overrides the log directory.
pub const TROWSER_LOG_DIR_ENV: &str = "TROWSER_LOG_DIR";
/// Internal environment variable used by the parent CLI to request daemon readiness signaling.
pub const TROWSER_DAEMON_READY_FILE_ENV: &str = "TROWSER_DAEMON_READY_FILE";

/// Config loading error.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Config file could not be read.
    #[error("failed to read config file {}: {source}", path.display())]
    Read {
        /// File path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Config file could not be parsed.
    #[error("failed to parse config file {}: {source}", path.display())]
    Parse {
        /// File path.
        path: PathBuf,
        /// TOML parse error.
        source: toml::de::Error,
    },
    /// The runtime directory may be somebody else's.
    #[error(
        "the runtime directory {0}; remove it, or set XDG_RUNTIME_DIR or TROWSER_RUNTIME_DIR to a directory of your own"
    )]
    RuntimeDir(std::io::Error),
}

/// Result alias for config operations.
pub type ConfigResult<T> = Result<T, ConfigError>;

/// Which browser backend new tabs run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendSelection {
    /// Chromium over the Chrome `DevTools` Protocol.
    #[default]
    #[serde(alias = "chromium-cdp", alias = "chromium_cdp")]
    Cdp,
    /// trowser's own engine (`bmux_html`) hosted in the daemon.
    Native,
    /// The native engine when the build has it (and `browser.sites` does not
    /// send the site to CDP), with a CDP fallback when the native engine
    /// cannot load or render a page. Builds without the native engine use
    /// CDP for everything but local files.
    Auto,
}

impl BackendSelection {
    /// The config and CLI spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cdp => "cdp",
            Self::Native => "native",
            Self::Auto => "auto",
        }
    }
}

impl BrowserConfig {
    /// The `sites` override for `host`: the longest configured host equal to
    /// it or a parent domain of it.
    #[must_use]
    pub fn site_backend(&self, host: &str) -> Option<BackendSelection> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.sites
            .iter()
            .filter_map(|(site, backend)| {
                let site = site.trim_start_matches("*.").trim_end_matches('.');
                let site = site.to_ascii_lowercase();
                let matches = host == site
                    || host
                        .strip_suffix(&site)
                        .is_some_and(|prefix| prefix.ends_with('.'));
                matches.then_some((site.len(), *backend))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, backend)| backend)
    }
}

impl std::fmt::Display for BackendSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How native-backend tabs are isolated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationConfig {
    /// One document worker thread per tab inside the daemon.
    #[default]
    Thread,
    /// A process per site (reserved; not implemented yet).
    Process,
}

/// Browser backend configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// Backend for new tabs: `auto` (default; native with a CDP fallback),
    /// `native`, or `cdp`. `chromium-cdp` is accepted for `cdp`.
    pub backend: BackendSelection,
    /// Per-site backend overrides for `auto`: host (`example.com` also
    /// matches its subdomains; a leading `*.` is accepted) to `cdp` or
    /// `native`. The most specific matching host wins.
    pub sites: BTreeMap<String, BackendSelection>,
    /// Under `auto`, reopen a page on CDP when the native engine fails to
    /// load it, or loads it with no content (a page that needs features the
    /// native engine lacks).
    pub native_fallback: bool,
    /// Optional browser binary path.
    pub binary: Option<PathBuf>,
    /// Launch backend in headless mode when supported.
    pub headless: bool,
    /// Browser profile mode/name: `default`, `temporary`, `private`, or a custom persistent profile name.
    pub profile: String,
    /// Isolation of native-backend tabs.
    pub isolation: IsolationConfig,
    /// Run page scripts in native-backend tabs (when built with scripts).
    pub native_scripts: bool,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            backend: BackendSelection::Auto,
            sites: BTreeMap::new(),
            native_fallback: true,
            binary: None,
            headless: true,
            profile: "default".to_string(),
            isolation: IsolationConfig::Thread,
            native_scripts: true,
        }
    }
}

/// The render mode pages open in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderModeConfig {
    /// The page as the native engine lays it out on the terminal grid. Tabs
    /// that can't be shown visually (CDP tabs) fall back to reader mode.
    #[default]
    Visual,
    /// The main content as semantic blocks.
    Reader,
    /// Every block, with page chrome collapsed.
    Page,
}

/// Rendering configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderConfig {
    /// The render mode pages open in (`m` cycles modes at runtime).
    pub mode: RenderModeConfig,
    /// Prefer semantic/accessibility extraction before visual fallbacks.
    pub semantic_first: bool,
    /// Enable terminal image protocols when supported.
    pub images: bool,
    /// Maximum width used for plain text wrapping.
    pub max_width: u16,
    /// Move already drawn rows with terminal scroll regions when the page
    /// scrolls, instead of rewriting every visible row.
    ///
    /// The result on screen is identical; only fewer bytes are written. Turn
    /// it off for a terminal that mishandles scroll regions (DECSTBM).
    pub scroll_regions: bool,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            mode: RenderModeConfig::Visual,
            semantic_first: true,
            images: true,
            max_width: 100,
            scroll_regions: true,
        }
    }
}

/// Resource and memory policy configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "config booleans map directly to independent resource classes"
)]
pub struct ResourcePolicyConfig {
    /// Optional maximum active tabs before the daemon should reject new tabs.
    ///
    /// `None` means unlimited tabs.
    pub max_tabs: Option<usize>,
    /// Optional maximum awake browser tabs before inactive tabs are put to sleep.
    ///
    /// `None` keeps every tab backed by a live browser target.
    pub max_awake_tabs: Option<usize>,
    /// Block image requests by default.
    pub block_images: bool,
    /// Block video/audio requests by default.
    pub block_video: bool,
    /// Block web font requests by default.
    pub block_fonts: bool,
    /// Block common ad URL patterns by default.
    pub block_ads: bool,
    /// Block common tracker URL patterns by default.
    pub block_trackers: bool,
    /// Largest script heap, in MiB, one native tab's page may allocate. A page
    /// that exceeds it stops running scripts and keeps its last render. `0` sets
    /// no limit (`browser.native_scripts = false` turns scripts off).
    pub script_memory_mb: u64,
    /// Most memory, in MiB, one native tab's page may take outside its script
    /// heap: its document and those of its frames (elements, attributes, text),
    /// canvases, decoded images and blobs. Layout and computed styles are not
    /// counted. A page that exceeds it stops running scripts and keeps its last
    /// render; markup past it is left out. `0` sets no limit.
    pub page_memory_mb: u64,
    /// Longest CPU time, in milliseconds, one script turn of a native tab may
    /// run (one script, timer, animation frame or event's listeners) before it
    /// is interrupted. Later turns still run, so an unresponsive page cannot
    /// hang its tab. `0` counts as 1 ms.
    pub script_turn_ms: u64,
    /// Largest cache of compiled page scripts, in MiB, the daemon keeps for all
    /// native tabs together (pages that load the same bundle again skip
    /// compiling it). `0` turns the cache off. Only the `bmux_js` engine has a
    /// settable cache.
    pub script_code_cache_mb: u64,
    /// Largest cache, in MiB, of what native pages downloaded (stylesheets,
    /// scripts, images), kept in the daemon's memory for all native tabs
    /// together, as far as servers allow it. Pages use only what pages of their
    /// own site loaded. `0` turns the cache off.
    pub http_cache_mb: u64,
    /// Largest cache, in MiB, of the same downloads in files of the profile, which
    /// are still there when the daemon is started again. `0` keeps none, as do the
    /// profiles `temporary` and `private`, and `http_cache_mb = 0`.
    pub http_disk_cache_mb: u64,
    /// Most native pages the daemon keeps once their tab went on to another page,
    /// of all tabs together: Back and Forward show them at once, as they were left.
    /// They do nothing meanwhile, and go after ten minutes. Each takes as much
    /// memory as an open page. `0` keeps none: pages are loaded again.
    pub kept_pages: usize,
}

impl ResourcePolicyConfig {
    /// The default script heap bound of one native tab (256 MiB).
    pub const DEFAULT_SCRIPT_MEMORY_MB: u64 = 256;
    /// The default bound on a native page's memory outside its script heap
    /// (256 MiB; the documents of large articles take 9 to 29 MiB).
    pub const DEFAULT_PAGE_MEMORY_MB: u64 = 256;
    /// The default CPU time of one script turn (10 s; large libraries take
    /// seconds to evaluate the first time).
    pub const DEFAULT_SCRIPT_TURN_MS: u64 = 10_000;
    /// The default compiled-script cache bound (192 MiB).
    pub const DEFAULT_SCRIPT_CODE_CACHE_MB: u64 = 192;
    /// The default bound on the cache of downloads (64 MiB; the files of a page
    /// of a large web application take about 8 MiB).
    pub const DEFAULT_HTTP_CACHE_MB: u64 = 64;
    /// The default bound on the files of the cache of downloads (320 MiB).
    pub const DEFAULT_HTTP_DISK_CACHE_MB: u64 = 320;
    /// How many pages are kept for going back by default.
    pub const DEFAULT_KEPT_PAGES: usize = 4;
}

impl Default for ResourcePolicyConfig {
    fn default() -> Self {
        Self {
            max_tabs: None,
            max_awake_tabs: Some(8),
            block_images: false,
            block_video: false,
            block_fonts: false,
            block_ads: true,
            block_trackers: true,
            script_memory_mb: Self::DEFAULT_SCRIPT_MEMORY_MB,
            page_memory_mb: Self::DEFAULT_PAGE_MEMORY_MB,
            script_turn_ms: Self::DEFAULT_SCRIPT_TURN_MS,
            script_code_cache_mb: Self::DEFAULT_SCRIPT_CODE_CACHE_MB,
            http_cache_mb: Self::DEFAULT_HTTP_CACHE_MB,
            http_disk_cache_mb: Self::DEFAULT_HTTP_DISK_CACHE_MB,
            kept_pages: Self::DEFAULT_KEPT_PAGES,
        }
    }
}

/// Network limits for backends that fetch pages themselves (the native
/// backend; Chromium applies its own).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// Redirects followed per navigation.
    pub max_redirects: usize,
    /// Seconds one navigation may take, redirects and body included. It is the limit of the
    /// images, styles and scripts of a page, too.
    pub timeout_secs: u64,
    /// Seconds the response to a page's `fetch()` or `XMLHttpRequest` may take to begin; its
    /// body may last. Pages whose server answers once it has news (long polling) need more
    /// than others.
    pub script_request_timeout_secs: u64,
    /// Seconds connecting (TCP and TLS) may take.
    pub connect_timeout_secs: u64,
    /// Largest response body accepted, in bytes.
    pub max_response_bytes: u64,
    /// `User-Agent` header; `None` sends trowser's own.
    pub user_agent: Option<String>,
    /// Ask servers that say they speak HTTP/3 over it: over QUIC, which is UDP. Where that does
    /// not work, HTTP/2 is used as before.
    pub http3: bool,
    /// Keep the scripts of pages from the internet from asking this computer and devices in the
    /// local network, and those of pages from the local network from asking this computer.
    /// Pages from this computer (localhost and files) may ask everything.
    pub block_private_networks: bool,
    /// Sites whose scripts may all the same: hosts of pages, each with the hosts under it.
    pub private_network_sites: BTreeSet<String>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            max_redirects: 10,
            timeout_secs: 30,
            script_request_timeout_secs: 300,
            connect_timeout_secs: 10,
            max_response_bytes: 16 * 1024 * 1024,
            user_agent: None,
            http3: true,
            block_private_networks: true,
            private_network_sites: BTreeSet::new(),
        }
    }
}

/// Color theme of the interactive browser's chrome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiThemeConfig {
    /// Light when the terminal says its background is light (`COLORFGBG`),
    /// else dark.
    #[default]
    Auto,
    /// Dark chrome.
    Dark,
    /// Light chrome.
    Light,
}

/// Glyphs the interactive browser's chrome uses for icons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiIconsConfig {
    /// Unicode symbols found in common terminal fonts.
    #[default]
    Unicode,
    /// Nerd Font icons (needs a patched font).
    Nerd,
    /// Plain ASCII.
    Ascii,
}

/// Interactive browser chrome configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Color theme.
    pub theme: UiThemeConfig,
    /// Icon glyphs.
    pub icons: UiIconsConfig,
    /// Search URL for omnibox input that is not an address; `{}` is replaced
    /// by the URL-encoded query.
    pub search_url: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: UiThemeConfig::Auto,
            icons: UiIconsConfig::Unicode,
            search_url: "https://lite.duckduckgo.com/lite/?q={}".to_string(),
        }
    }
}

/// Top-level trowser config.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrowserConfig {
    /// Browser backend configuration.
    pub browser: BrowserConfig,
    /// Terminal rendering configuration.
    pub render: RenderConfig,
    /// Resource policy configuration.
    pub resources: ResourcePolicyConfig,
    /// Network limits for the native backend.
    pub network: NetworkConfig,
    /// Interactive browser chrome.
    pub ui: UiConfig,
    /// Interactive key binding overrides: action name to key strokes such as
    /// `"ctrl+r"` or `"shift+g"`. Listed actions replace their defaults; an
    /// empty list unbinds the action.
    pub keys: BTreeMap<String, Vec<String>>,
}

impl TrowserConfig {
    /// Loads config from the default path or an explicit env override.
    ///
    /// Missing config files are treated as defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if an existing config file cannot be read or parsed.
    pub fn load(paths: &ConfigPaths) -> ConfigResult<Self> {
        let path =
            std::env::var_os(TROWSER_CONFIG_ENV).map_or_else(|| paths.config_file(), PathBuf::from);

        if !path.exists() {
            return Ok(Self::default());
        }

        let contents = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        toml::from_str(&contents).map_err(|source| ConfigError::Parse { path, source })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackendSelection, ConfigPaths, IsolationConfig, NetworkConfig, RenderConfig,
        ResourcePolicyConfig, TrowserConfig, UiConfig, UiIconsConfig, UiThemeConfig,
    };

    #[test]
    fn rooted_paths_stay_under_their_root() {
        let root = std::path::Path::new("/tmp/trowser-profile");
        let paths = ConfigPaths::rooted(root);
        for path in [
            paths.config_dir(),
            paths.runtime_dir(),
            paths.data_dir(),
            paths.state_dir(),
            paths.log_dir(),
            paths.session_file(),
            paths.server_socket_path(),
        ] {
            assert!(path.starts_with(root), "{}", path.display());
        }
        assert_ne!(paths.runtime_dir(), paths.state_dir());
    }

    #[test]
    fn ui_config_defaults_and_overrides() {
        let defaults = TrowserConfig::default().ui;
        assert_eq!(defaults, UiConfig::default());
        assert_eq!(defaults.theme, UiThemeConfig::Auto);
        assert_eq!(defaults.icons, UiIconsConfig::Unicode);
        assert!(defaults.search_url.contains("{}"));
        let config =
            toml::from_str::<TrowserConfig>("[ui]\ntheme = \"light\"\nicons = \"ascii\"\n")
                .expect("config should parse");
        assert_eq!(config.ui.theme, UiThemeConfig::Light);
        assert_eq!(config.ui.icons, UiIconsConfig::Ascii);
        assert_eq!(config.ui.search_url, defaults.search_url);
        assert!(toml::from_str::<TrowserConfig>("[ui]\ntheme = \"neon\"\n").is_err());
    }

    #[test]
    fn backend_defaults_to_auto_and_accepts_every_selection() {
        assert_eq!(
            TrowserConfig::default().browser.backend,
            BackendSelection::Auto
        );
        assert!(TrowserConfig::default().browser.native_fallback);
        for (text, expected) in [
            ("cdp", BackendSelection::Cdp),
            ("chromium-cdp", BackendSelection::Cdp),
            ("native", BackendSelection::Native),
            ("auto", BackendSelection::Auto),
        ] {
            let config =
                toml::from_str::<TrowserConfig>(&format!("[browser]\nbackend = \"{text}\"\n"))
                    .expect("config should parse");
            assert_eq!(config.browser.backend, expected, "{text}");
            assert!(
                config.browser.headless,
                "unset browser keys keep their defaults"
            );
        }
        assert!(toml::from_str::<TrowserConfig>("[browser]\nbackend = \"gecko\"\n").is_err());
    }

    #[test]
    fn site_overrides_match_hosts_and_subdomains() {
        let config = toml::from_str::<TrowserConfig>(
            "[browser.sites]\n\"example.com\" = \"cdp\"\n\"*.docs.example.com\" = \"native\"\n",
        )
        .expect("config should parse");
        let browser = &config.browser;
        assert_eq!(
            browser.site_backend("example.com"),
            Some(BackendSelection::Cdp)
        );
        assert_eq!(
            browser.site_backend("WWW.Example.com"),
            Some(BackendSelection::Cdp)
        );
        assert_eq!(
            browser.site_backend("api.docs.example.com"),
            Some(BackendSelection::Native)
        );
        assert_eq!(
            browser.site_backend("docs.example.com"),
            Some(BackendSelection::Native)
        );
        assert_eq!(browser.site_backend("notexample.com"), None);
        assert_eq!(browser.site_backend("example.org"), None);
    }

    #[test]
    fn pages_can_be_let_into_private_networks() {
        let config = toml::from_str::<TrowserConfig>(
            "[network]\nblock_private_networks = false\nprivate_network_sites = [\"example.com\"]\n",
        )
        .expect("config should parse");
        assert!(!config.network.block_private_networks);
        assert!(config.network.private_network_sites.contains("example.com"));
        assert_eq!(config.network.max_redirects, 10);
    }

    #[test]
    fn native_isolation_and_network_limits_parse_with_defaults() {
        let defaults = TrowserConfig::default();
        assert_eq!(defaults.browser.isolation, IsolationConfig::Thread);
        assert_eq!(defaults.network, NetworkConfig::default());
        let config = toml::from_str::<TrowserConfig>(
            "[browser]\nisolation = \"process\"\n[network]\nmax_redirects = 3\ntimeout_secs = 5\nhttp3 = false\n",
        )
        .expect("config should parse");
        assert_eq!(config.browser.isolation, IsolationConfig::Process);
        assert_eq!(config.network.max_redirects, 3);
        assert_eq!(config.network.timeout_secs, 5);
        assert_eq!(config.network.script_request_timeout_secs, 300);
        assert!(!config.network.http3);
        assert!(defaults.network.http3);
        assert!(config.network.block_private_networks);
        assert!(config.network.private_network_sites.is_empty());
        assert_eq!(
            config.network.max_response_bytes,
            NetworkConfig::default().max_response_bytes
        );
        let round_trip = toml::to_string(&config).expect("serialize config");
        assert_eq!(
            toml::from_str::<TrowserConfig>(&round_trip).unwrap(),
            config
        );
    }

    #[test]
    fn resource_policy_defaults_to_unlimited_logical_tabs() {
        let resources = ResourcePolicyConfig::default();

        assert_eq!(resources.max_tabs, None);
        assert_eq!(resources.max_awake_tabs, Some(8));
    }

    #[test]
    fn config_accepts_explicit_tab_limits() {
        let config =
            toml::from_str::<TrowserConfig>("[resources]\nmax_tabs = 12\nmax_awake_tabs = 3\n")
                .expect("config should parse");

        assert_eq!(config.resources.max_tabs, Some(12));
        assert_eq!(config.resources.max_awake_tabs, Some(3));
    }

    #[test]
    fn page_bounds_default_and_parse() {
        let defaults = ResourcePolicyConfig::default();
        assert_eq!(defaults.script_memory_mb, 256);
        assert_eq!(defaults.page_memory_mb, 256);
        assert_eq!(defaults.script_turn_ms, 10_000);
        assert_eq!(defaults.script_code_cache_mb, 192);
        assert_eq!(defaults.http_cache_mb, 64);
        assert_eq!(defaults.http_disk_cache_mb, 320);

        // A config written before the fields existed keeps the defaults.
        let old = toml::from_str::<TrowserConfig>("[resources]\nmax_tabs = 2\n")
            .expect("config should parse");
        assert_eq!(old.resources.script_memory_mb, 256);
        assert_eq!(old.resources.page_memory_mb, 256);
        assert_eq!(old.resources.script_code_cache_mb, 192);
        assert_eq!(old.resources.http_cache_mb, 64);
        assert_eq!(old.resources.http_disk_cache_mb, 320);

        let config = toml::from_str::<TrowserConfig>(
            "[resources]\nscript_memory_mb = 64\npage_memory_mb = 0\nscript_turn_ms = 500\n\
             script_code_cache_mb = 0\nhttp_cache_mb = 8\nhttp_disk_cache_mb = 9\n",
        )
        .expect("config should parse");
        assert_eq!(config.resources.script_memory_mb, 64);
        assert_eq!(config.resources.page_memory_mb, 0);
        assert_eq!(config.resources.script_turn_ms, 500);
        assert_eq!(config.resources.script_code_cache_mb, 0);
        assert_eq!(config.resources.http_cache_mb, 8);
        assert_eq!(config.resources.http_disk_cache_mb, 9);

        let written = toml::to_string(&config).expect("config should serialize");
        let read = toml::from_str::<TrowserConfig>(&written).expect("config should parse");
        assert_eq!(read, config);
    }

    #[test]
    fn scroll_regions_default_on_and_can_be_disabled() {
        assert!(RenderConfig::default().scroll_regions);
        let config = toml::from_str::<TrowserConfig>("[render]\nscroll_regions = false\n")
            .expect("config should parse");

        assert!(!config.render.scroll_regions);
        assert!(
            config.render.images,
            "unset render keys keep their defaults"
        );
    }

    #[test]
    fn config_accepts_key_binding_overrides() {
        let config =
            toml::from_str::<TrowserConfig>("[keys]\nreload = [\"ctrl+r\", \"f5\"]\nquit = []\n")
                .expect("config should parse");

        assert_eq!(
            config.keys.get("reload"),
            Some(&vec!["ctrl+r".to_string(), "f5".to_string()])
        );
        assert_eq!(config.keys.get("quit"), Some(&Vec::new()));
        assert!(TrowserConfig::default().keys.is_empty());
    }

    #[test]
    fn profile_state_lives_under_the_state_dir() {
        let root = std::path::PathBuf::from("/x");
        let paths = super::ConfigPaths {
            config_dir: root.join("config"),
            runtime_dir: root.join("run"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            log_dir: root.join("log"),
            runtime_name: "default".to_string(),
            shared_root: None,
        };
        assert_eq!(
            paths.profile_state_dir("work"),
            root.join("state/profiles/work")
        );
        assert_eq!(
            paths.cookie_file("work"),
            root.join("state/profiles/work/cookies.json")
        );
        assert_eq!(
            paths.http_cache_dir("work"),
            root.join("state/profiles/work/http-cache")
        );
    }
}

/// Platform-aware trowser paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    config_dir: PathBuf,
    runtime_dir: PathBuf,
    data_dir: PathBuf,
    state_dir: PathBuf,
    log_dir: PathBuf,
    runtime_name: String,
    /// The directory of ours among everybody's temporary files that holds `runtime_dir`, when
    /// the environment names no place for it.
    shared_root: Option<PathBuf>,
}

impl ConfigPaths {
    /// Resolves paths from platform defaults and environment overrides.
    #[must_use]
    pub fn resolve() -> Self {
        let runtime_name = std::env::var(TROWSER_RUNTIME_NAME_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "default".to_string());

        let config_dir = env_path(TROWSER_CONFIG_DIR_ENV).unwrap_or_else(default_config_dir);
        let chosen = env_path(TROWSER_RUNTIME_DIR_ENV)
            .or_else(|| env_path("XDG_RUNTIME_DIR").map(|directory| directory.join("trowser")));
        let shared_root = chosen.is_none().then(shared_runtime_root);
        let runtime_dir = chosen
            .or_else(|| shared_root.clone())
            .unwrap_or_default()
            .join(&runtime_name);
        let data_dir = env_path(TROWSER_DATA_DIR_ENV).unwrap_or_else(default_data_dir);
        let state_dir = env_path(TROWSER_STATE_DIR_ENV).unwrap_or_else(default_state_dir);
        let log_dir = env_path(TROWSER_LOG_DIR_ENV).unwrap_or_else(|| state_dir.join("logs"));

        Self {
            config_dir,
            runtime_dir,
            data_dir,
            state_dir,
            log_dir,
            runtime_name,
            shared_root,
        }
    }

    /// Paths of a profile isolated under `root` (config, runtime, data, state
    /// and logs in subdirectories), ignoring the environment: for tests and
    /// throwaway profiles.
    #[must_use]
    pub fn rooted(root: &std::path::Path) -> Self {
        let runtime_name = "default".to_string();
        let state_dir = root.join("state");
        Self {
            config_dir: root.join("config"),
            runtime_dir: root.join("runtime").join(&runtime_name),
            data_dir: root.join("data"),
            log_dir: state_dir.join("logs"),
            state_dir,
            runtime_name,
            shared_root: None,
        }
    }

    /// Makes sure that the runtime directory is not somebody else's: call it before using
    /// anything in there. Only one among everybody's temporary files is looked at (and
    /// created), not one that the environment names.
    ///
    /// # Errors
    ///
    /// * It is not a directory that this user owns and nobody else can enter.
    pub fn claim_runtime_dir(&self) -> Result<(), ConfigError> {
        self.shared_root.as_ref().map_or(Ok(()), |root| {
            trowser_private_files::claim_dir(root).map_err(ConfigError::RuntimeDir)
        })
    }

    /// The paths with the runtime directory that earlier versions used in place of
    /// this one, if this user has one: a daemon may still run there.
    #[cfg(unix)]
    #[must_use]
    pub fn older_runtime(&self) -> Option<Self> {
        self.shared_root.as_ref()?;
        let root = std::env::temp_dir().join("trowser");
        let runtime_dir = root.join(&self.runtime_name);
        // Anybody could have made it.
        [&root, &runtime_dir]
            .iter()
            .all(|directory| trowser_private_files::is_own_dir(directory))
            .then(|| Self {
                runtime_dir,
                shared_root: None,
                ..self.clone()
            })
    }

    /// Returns the selected runtime name.
    #[must_use]
    pub fn runtime_name(&self) -> &str {
        &self.runtime_name
    }

    /// Returns the config directory.
    #[must_use]
    pub fn config_dir(&self) -> PathBuf {
        self.config_dir.clone()
    }

    /// Returns the default config file path.
    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Returns the runtime directory.
    #[must_use]
    pub fn runtime_dir(&self) -> PathBuf {
        self.runtime_dir.clone()
    }

    /// Returns the data directory.
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    /// Returns the state directory.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.clone()
    }

    /// Returns the log directory.
    #[must_use]
    pub fn log_dir(&self) -> PathBuf {
        self.log_dir.clone()
    }

    /// Returns the local daemon socket path on Unix-like platforms.
    #[must_use]
    pub fn server_socket_path(&self) -> PathBuf {
        self.runtime_dir.join("trowser.sock")
    }

    /// Returns the local daemon pid file path.
    #[must_use]
    pub fn daemon_pid_path(&self) -> PathBuf {
        self.runtime_dir.join("daemon.pid")
    }

    /// Returns the persisted session snapshot path.
    #[must_use]
    pub fn session_file(&self) -> PathBuf {
        self.state_dir.join(&self.runtime_name).join("session.json")
    }

    /// Returns the root directory for persistent Chromium profiles.
    #[must_use]
    pub fn profiles_dir(&self) -> PathBuf {
        self.data_dir.join("profiles")
    }

    /// Returns the state directory of browser profile `profile` (its cookie
    /// jar and other session state the daemon persists for it).
    #[must_use]
    pub fn profile_state_dir(&self, profile: &str) -> PathBuf {
        self.state_dir.join("profiles").join(profile)
    }

    /// Returns the cookie jar file of browser profile `profile`.
    #[must_use]
    pub fn cookie_file(&self, profile: &str) -> PathBuf {
        self.profile_state_dir(profile).join("cookies.json")
    }

    /// Returns the file of the servers known to speak HTTP/3 of browser profile `profile`.
    #[must_use]
    pub fn http3_file(&self, profile: &str) -> PathBuf {
        self.profile_state_dir(profile).join("http3.json")
    }

    /// Returns the directory of the `localStorage` of pages of browser profile `profile`.
    #[must_use]
    pub fn local_storage_dir(&self, profile: &str) -> PathBuf {
        self.profile_state_dir(profile).join("local-storage")
    }

    /// Returns the directory of what pages of browser profile `profile` downloaded.
    #[must_use]
    pub fn http_cache_dir(&self, profile: &str) -> PathBuf {
        self.profile_state_dir(profile).join("http-cache")
    }
}

impl Default for ConfigPaths {
    fn default() -> Self {
        Self::resolve()
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("trowser")
}

fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("trowser")
}

fn default_state_dir() -> PathBuf {
    dirs::state_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("trowser")
}

/// Where the runtime directory goes without a word from the environment. (With a short name:
/// a socket's path has little room.)
fn shared_runtime_root() -> PathBuf {
    #[cfg(unix)]
    let name = format!("trowser-{}", trowser_private_files::user_id());
    #[cfg(not(unix))]
    let name = "trowser";
    std::env::temp_dir().join(name)
}
