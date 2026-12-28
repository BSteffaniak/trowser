#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Chromium `CDP` browser backend for trowser.
//!
//! This crate is intentionally the only place where Chromium/CDP-specific
//! implementation details should live.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use trowser_browser::{
    BrowserBackend, BrowserCapabilities, BrowserError, BrowserResult, ConsoleStore, ExtractedPage,
    NavigateRequest, TabConsole,
};
use trowser_render::{SemanticPage, SemanticViewport};

mod console;
mod extract;
mod inspect;
mod keyring;
mod process;
mod sending;
mod settle;

use extract::PreviewCache;
use sending::Sending;
pub use settle::TabSettling;
use settle::{Mark, Requests};
use trowser_session_models::{ActionId, TabId};

/// Configuration for the Chromium/CDP backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpBackendConfig {
    /// Optional path to the Chromium-compatible browser binary.
    pub browser_binary: Option<PathBuf>,
    /// Whether to launch the browser in headless mode.
    pub headless: bool,
    /// Resource blocking policy applied to new page targets.
    pub resource_policy: CdpResourcePolicy,
    /// Optional persistent Chromium user-data-dir.
    pub profile_dir: Option<PathBuf>,
    /// Where what pages log goes. The daemon owns it: it closes a tab's console, not this
    /// backend.
    pub consoles: ConsoleStore,
}

impl Default for CdpBackendConfig {
    fn default() -> Self {
        Self {
            browser_binary: None,
            headless: true,
            resource_policy: CdpResourcePolicy::default(),
            profile_dir: None,
            consoles: ConsoleStore::default(),
        }
    }
}

/// Resource blocking policy for Chromium page targets.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "resource policy booleans map directly to independent CDP URL pattern groups"
)]
pub struct CdpResourcePolicy {
    /// Block image requests.
    pub block_images: bool,
    /// Block media requests.
    pub block_media: bool,
    /// Block web font requests.
    pub block_fonts: bool,
    /// Block common ad URL patterns.
    pub block_ads: bool,
    /// Block common tracker URL patterns.
    pub block_trackers: bool,
}

impl Default for CdpResourcePolicy {
    fn default() -> Self {
        Self {
            block_images: false,
            block_media: false,
            block_fonts: false,
            block_ads: true,
            block_trackers: true,
        }
    }
}

/// Placeholder Chromium/CDP backend.
#[derive(Debug, Clone)]
pub struct CdpBackend {
    config: CdpBackendConfig,
}

impl CdpBackend {
    /// Creates a Chromium/CDP backend placeholder.
    #[must_use]
    pub const fn new(config: CdpBackendConfig) -> Self {
        Self { config }
    }

    /// Returns the backend config.
    #[must_use]
    pub const fn config(&self) -> &CdpBackendConfig {
        &self.config
    }
}

/// Browser binary discovery result for `CDP` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserDiscovery {
    /// First matching browser executable.
    pub binary: Option<PathBuf>,
    /// Candidate executable names that were checked.
    pub candidates: Vec<String>,
}

impl BrowserDiscovery {
    /// Returns true when a Chromium-compatible browser binary was found.
    #[must_use]
    pub const fn found(&self) -> bool {
        self.binary.is_some()
    }
}

/// Errors produced by the Chromium `CDP` backend.
#[derive(Debug, Error)]
pub enum CdpError {
    /// No Chromium-compatible browser binary could be found.
    #[error("Chromium-compatible browser binary was not found")]
    BrowserNotFound,
    /// The `DevToolsActivePort` file could not be read.
    #[error("failed to read Chromium DevToolsActivePort: {0}")]
    DevToolsPortIo(std::io::Error),
    /// Browser process failed to spawn.
    #[error("failed to launch browser: {0}")]
    Launch(std::io::Error),
    /// Browser temporary profile directory could not be created.
    #[error("failed to create temporary browser profile: {0}")]
    TempDir(std::io::Error),
    /// A kept browser profile could not be created.
    #[error("failed to create the browser profile: {0}")]
    Profile(std::io::Error),
    /// Persistent Chromium profile is already owned by another process.
    #[error("Chromium profile is already in use: {0}")]
    ProfileInUse(PathBuf),
    /// Stale Chromium profile ownership files could not be removed.
    #[error("failed to recover stale Chromium profile ownership: {0}")]
    ProfileRecovery(std::io::Error),
    /// A crashing persistent profile could not be preserved for recovery.
    #[error("failed to preserve crashing Chromium profile: {0}")]
    ProfileBackup(std::io::Error),
    /// Browser process exited before its `DevTools` endpoint became ready.
    #[error("Chromium exited before exposing its DevTools endpoint ({status}){details}")]
    DevToolsExited {
        /// Browser exit status.
        status: ExitStatus,
        /// Bounded browser diagnostic output.
        details: String,
    },
    /// Browser did not expose its `DevTools` endpoint in time.
    #[error("timed out waiting for Chromium DevTools endpoint{details}")]
    DevToolsTimeout {
        /// Bounded browser diagnostic output.
        details: String,
    },
    /// Chromium wrote an invalid dynamic `DevTools` port file.
    #[error("invalid Chromium DevToolsActivePort file: {0}")]
    DevToolsPort(String),
    /// HTTP request to the `CDP` discovery endpoint failed.
    #[error("CDP HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// WebSocket transport failed.
    #[error("CDP WebSocket failed: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    /// `CDP` JSON serialization failed.
    #[error("CDP JSON failed: {0}")]
    Json(#[from] serde_json::Error),
    /// `CDP` returned an error object.
    #[error("CDP method {method} failed: {message}")]
    Method { method: String, message: String },
    /// A `CDP` request or event wait exceeded its deadline.
    #[error("CDP operation timed out: {0}")]
    OperationTimeout(String),
    /// The browser holds its requests back.
    #[error("Chromium is not sending requests{}", sending::keyring_advice(*uses_keyring))]
    NotSending {
        /// Its profile needs the desktop's keyring.
        uses_keyring: bool,
    },
    /// Expected `CDP` response field was missing.
    #[error("CDP response missing field: {0}")]
    MissingField(&'static str),
    /// Requested browser history entry does not exist.
    #[error("no matching browser navigation history entry")]
    NavigationHistory,
    /// Requested page action could not be performed.
    #[error("CDP page action failed: {0}")]
    PageAction(String),
    /// Extracted page data had an unexpected shape.
    #[error("CDP semantic extraction failed: {0}")]
    Extraction(String),
}

/// Result alias for Chromium `CDP` operations.
pub type CdpResult<T> = Result<T, CdpError>;

/// Finds a Chromium-compatible browser binary on the current platform.
#[must_use]
pub fn discover_browser_binary(configured: Option<&PathBuf>) -> BrowserDiscovery {
    if let Some(path) = configured
        && path.exists()
    {
        return BrowserDiscovery {
            binary: Some(path.clone()),
            candidates: vec![path.to_string_lossy().into_owned()],
        };
    }

    let candidates = default_browser_candidates();
    let binary = candidates
        .iter()
        .find_map(|candidate| find_on_path(candidate));
    BrowserDiscovery { binary, candidates }
}

/// Persistent Chromium process controlled by `CDP`.
pub struct CdpBrowser {
    child: Child,
    browser_web_socket_url: String,
    _profile: Option<tempfile::TempDir>,
    port: u16,
    resource_policy: CdpResourcePolicy,
    pages: BTreeMap<TabId, CdpPage>,
    sending: Sending,
    consoles: ConsoleStore,
}

impl std::fmt::Debug for CdpBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpBrowser")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl CdpBrowser {
    /// Launches a persistent Chromium process for repeated navigations.
    ///
    /// # Errors
    ///
    /// Returns an error if a browser binary cannot be found, a profile directory cannot
    /// be created, Chromium fails to spawn, or its `DevTools` endpoint does not become ready.
    pub async fn launch(config: &CdpBackendConfig) -> CdpResult<Self> {
        let discovery = discover_browser_binary(config.browser_binary.as_ref());
        let browser_binary = discovery.binary.ok_or(CdpError::BrowserNotFound)?;
        match Self::launch_once(config, &browser_binary).await {
            Err(error @ CdpError::DevToolsExited { .. }) => {
                let Some(profile_dir) = config.profile_dir.as_ref() else {
                    return Err(error);
                };
                preserve_crashing_profile(profile_dir)?;
                Self::launch_once(config, &browser_binary)
                    .await
                    .map_err(|retry_error| {
                        CdpError::PageAction(format!(
                            "Chromium profile recovery failed after {error}: {retry_error}"
                        ))
                    })
            }
            result => result,
        }
    }

    async fn launch_once(config: &CdpBackendConfig, browser_binary: &Path) -> CdpResult<Self> {
        let (profile_path, profile, basic) = if let Some(profile_dir) = &config.profile_dir {
            let basic = keyring::prepare_profile(profile_dir).map_err(CdpError::Profile)?;
            (profile_dir.clone(), None, basic)
        } else {
            let mut builder = tempfile::Builder::new();
            // (`tempfile` leaves a directory's mode to the umask.)
            #[cfg(unix)]
            builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
            let profile = builder
                .prefix("trowser-cdp-")
                .tempdir()
                .map_err(CdpError::TempDir)?;
            (profile.path().to_path_buf(), Some(profile), true)
        };
        if profile.is_none() {
            recover_stale_profile_ownership(&profile_path)?;
        }
        let previous_devtools_port = read_devtools_port_file(&profile_path)?;
        let mut child = launch_browser(browser_binary, &profile_path, basic, config.headless)?;
        let stderr = capture_browser_stderr(&mut child);
        let endpoint =
            match wait_for_devtools(&mut child, &profile_path, previous_devtools_port.as_deref())
                .await
            {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    terminate_child(&mut child).await;
                    // The exit can be seen before the text the browser wrote is read.
                    let details = match stderr {
                        Some(capture) => {
                            browser_stderr_details(&drain_browser_stderr(capture).await)
                        }
                        None => String::new(),
                    };
                    return Err(match error {
                        CdpError::DevToolsExited { status, .. } => {
                            CdpError::DevToolsExited { status, details }
                        }
                        CdpError::DevToolsTimeout { .. } => CdpError::DevToolsTimeout { details },
                        error => error,
                    });
                }
            };
        Ok(Self {
            child,
            browser_web_socket_url: endpoint.browser_web_socket_url,
            _profile: profile,
            port: endpoint.port,
            resource_policy: config.resource_policy.clone(),
            pages: BTreeMap::new(),
            sending: Sending::new(!basic),
            consoles: config.consoles.clone(),
        })
    }

    /// Creates or replaces a `CDP` page for a trowser tab, navigates it, and extracts content.
    ///
    /// # Errors
    ///
    /// Returns an error if target creation, navigation, or extraction fails.
    pub async fn open_tab(
        &mut self,
        tab_id: TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        if self.pages.contains_key(&tab_id) {
            self.close_tab(&tab_id).await?;
        }
        // Held from the start, so that a tab closed while it loads (its caller dropped this)
        // has a page to close.
        let console = Some(self.consoles.tab(&tab_id));
        let sending = self.sending.clone();
        let page = CdpPage::create(self.port, &self.resource_policy, sending, console).await?;
        let page = self.pages.entry(tab_id.clone()).or_insert(page);
        let opened = async {
            page.set_viewport(viewport).await?;
            page.navigate(url).await
        }
        .await;
        if opened.is_err() {
            let _ = self.close_tab(&tab_id).await;
        }
        opened
    }

    /// Navigates an existing tab, creating the page target if necessary.
    ///
    /// # Errors
    ///
    /// Returns an error if target creation, navigation, or extraction fails.
    pub async fn navigate_tab(
        &mut self,
        tab_id: &TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        if !self.pages.contains_key(tab_id) {
            return self.open_tab(tab_id.clone(), url, viewport).await;
        }
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.navigate(url).await
    }

    /// Reloads a tab and extracts semantic content.
    ///
    /// # Errors
    ///
    /// Returns an error if the page target is missing or reload/extraction fails.
    pub async fn reload_tab(
        &mut self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.reload().await
    }

    /// Navigates a tab backward in history.
    ///
    /// # Errors
    ///
    /// Returns an error if no back entry exists or `CDP` navigation/extraction fails.
    pub async fn back_tab(
        &mut self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.back().await
    }

    /// Navigates a tab forward in history.
    ///
    /// # Errors
    ///
    /// Returns an error if no forward entry exists or `CDP` navigation/extraction fails.
    pub async fn forward_tab(
        &mut self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.forward().await
    }

    /// Scrolls a tab to an absolute CSS-pixel offset and extracts semantic content.
    ///
    /// # Errors
    ///
    /// Returns an error if the page target is missing or evaluation/extraction fails.
    pub async fn scroll_tab(
        &mut self,
        tab_id: &TabId,
        y_px: u32,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.scroll_to(y_px).await
    }

    /// Activates/clicks a stable DOM action in a tab and extracts semantic content.
    ///
    /// # Errors
    ///
    /// Returns an error if the action does not exist or `CDP` action/extraction fails.
    pub async fn activate_action(
        &mut self,
        tab_id: &TabId,
        action_id: &ActionId,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.activate_action(action_id).await
    }

    /// Inputs text into a stable DOM action in a tab and extracts semantic content.
    ///
    /// # Errors
    ///
    /// Returns an error if the action does not exist or `CDP` action/extraction fails.
    pub async fn input_text_action(
        &mut self,
        tab_id: &TabId,
        action_id: &ActionId,
        text: &str,
        viewport: Option<SemanticViewport>,
    ) -> CdpResult<SemanticPage> {
        let page = self.page_mut(tab_id)?;
        page.set_viewport(viewport).await?;
        page.input_text_action(action_id, text).await
    }

    /// Closes the browser page target for a tab.
    ///
    /// # Errors
    ///
    /// Returns an error if Chromium rejects the close request.
    pub async fn close_tab(&mut self, tab_id: &TabId) -> CdpResult<()> {
        if let Some(mut page) = self.pages.remove(tab_id) {
            // (What it logged last. Its console may outlive it: the tab may only go to sleep.)
            let _ = page.cdp.catch_up().await;
            close_page_target(self.port, &page.target_id).await?;
        }
        Ok(())
    }

    /// Takes in what the page of a tab logged since the last request to it. Does nothing for a
    /// tab without a page.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection to the page is gone.
    pub async fn catch_up(&mut self, tab_id: &TabId) -> CdpResult<()> {
        match self.pages.get_mut(tab_id) {
            Some(page) => page.cdp.catch_up().await,
            None => Ok(()),
        }
    }

    fn page_mut(&mut self, tab_id: &TabId) -> CdpResult<&mut CdpPage> {
        self.pages.get_mut(tab_id).ok_or_else(|| {
            CdpError::PageAction(format!("browser tab {} is not connected", tab_id.as_str()))
        })
    }

    /// Returns whether the Chromium child process is still running.
    ///
    /// # Errors
    ///
    /// Returns an error if the child process status cannot be queried.
    pub fn is_running(&mut self) -> CdpResult<bool> {
        self.child
            .try_wait()
            .map(|status| status.is_none())
            .map_err(CdpError::Launch)
    }

    /// The error of the last page asked for if the browser held its request back
    /// ([`CdpError::NotSending`]). Only a new browser is sure to ask the keyring again.
    #[must_use]
    pub fn stuck(&self) -> Option<CdpError> {
        self.sending.is_stuck().then(|| self.sending.error())
    }

    /// Requests graceful Chromium shutdown, then force-terminates it after a bounded deadline.
    ///
    /// # Errors
    ///
    /// Returns an error if graceful shutdown fails and process termination cannot be observed.
    pub async fn shutdown(&mut self) -> CdpResult<()> {
        if !self.is_running()? {
            return Ok(());
        }
        let _ = tokio::time::timeout(
            BROWSER_CLOSE_TIMEOUT,
            request_browser_close(&self.browser_web_socket_url),
        )
        .await;
        if !wait_for_child_exit(&mut self.child, BROWSER_CLOSE_TIMEOUT).await {
            terminate_child(&mut self.child).await;
        }
        Ok(())
    }
}

impl Drop for CdpBrowser {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

struct CdpPage {
    target_id: String,
    cdp: CdpConnection,
    viewport: Option<SemanticViewport>,
    previews: PreviewCache,
    sending: Sending,
    /// What the page had done when it was last read.
    mark: Option<Mark>,
    /// How many that settle it need it to be in front.
    in_front: u32,
    /// How many worlds watched it.
    worlds: u64,
}

impl CdpPage {
    async fn create(
        port: u16,
        resource_policy: &CdpResourcePolicy,
        sending: Sending,
        console: Option<TabConsole>,
    ) -> CdpResult<Self> {
        let target = create_page_target(port).await?;
        let mut cdp = CdpConnection::connect(&target.web_socket_debugger_url).await?;
        cdp.console = console;
        cdp.call("Page.enable", json!({})).await?;
        cdp.call("Runtime.enable", json!({})).await?;
        cdp.call("Accessibility.enable", json!({})).await?;
        cdp.call("Performance.enable", json!({})).await?;
        cdp.call("Network.enable", json!({})).await?;
        configure_resource_policy(&mut cdp, resource_policy).await?;
        Ok(Self {
            target_id: target.id,
            cdp,
            viewport: None,
            previews: PreviewCache::default(),
            sending,
            mark: None,
            in_front: 0,
            worlds: 0,
        })
    }

    async fn set_viewport(&mut self, viewport: Option<SemanticViewport>) -> CdpResult<()> {
        let Some(viewport) = viewport else {
            return Ok(());
        };
        if self.viewport == Some(viewport) {
            return Ok(());
        }
        self.cdp
            .call(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": viewport.width_px,
                    "height": viewport.height_px,
                    "deviceScaleFactor": 1,
                    "mobile": false,
                    "screenWidth": viewport.width_px,
                    "screenHeight": viewport.height_px,
                }),
            )
            .await?;
        self.viewport = Some(viewport);
        Ok(())
    }

    async fn navigate(&mut self, url: &str) -> CdpResult<SemanticPage> {
        self.cdp.requests.clear();
        self.cdp.navigate(url, &self.sending).await?;
        self.wait_for_page_load(Duration::from_secs(15)).await;
        self.extract().await
    }

    async fn reload(&mut self) -> CdpResult<SemanticPage> {
        self.cdp.call("Page.reload", json!({})).await?;
        self.wait_for_page_load(Duration::from_secs(15)).await;
        self.extract().await
    }

    async fn back(&mut self) -> CdpResult<SemanticPage> {
        let entry_id = self.history_entry(-1).await?;
        self.navigate_to_history_entry(entry_id).await
    }

    async fn forward(&mut self) -> CdpResult<SemanticPage> {
        let entry_id = self.history_entry(1).await?;
        self.navigate_to_history_entry(entry_id).await
    }

    async fn scroll_to(&mut self, y_px: u32) -> CdpResult<SemanticPage> {
        self.cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": format!("window.scrollTo(0, {y_px}); window.scrollY"),
                    "returnByValue": true,
                }),
            )
            .await?;
        self.extract().await
    }

    async fn activate_action(&mut self, action_id: &ActionId) -> CdpResult<SemanticPage> {
        match self.run_action(&activate_action_js(action_id)?).await? {
            CdpActionOutcome::Navigate(url) => self.navigate(&url).await,
            CdpActionOutcome::Clicked => {
                self.wait_for_page_load(Duration::from_secs(2)).await;
                self.extract().await
            }
        }
    }

    async fn input_text_action(
        &mut self,
        action_id: &ActionId,
        text: &str,
    ) -> CdpResult<SemanticPage> {
        let _ = self
            .run_action(&input_text_action_js(action_id, text)?)
            .await?;
        self.extract().await
    }

    async fn run_action(&mut self, expression: &str) -> CdpResult<CdpActionOutcome> {
        let result = self
            .cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(message) = runtime_exception_message(&result) {
            return Err(CdpError::PageAction(message));
        }
        let Some(value) = result.get("result").and_then(|value| value.get("value")) else {
            return Ok(CdpActionOutcome::Clicked);
        };
        if value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(value
                .get("navigate")
                .and_then(Value::as_str)
                .filter(|url| !url.trim().is_empty())
                .map_or(CdpActionOutcome::Clicked, |url| {
                    CdpActionOutcome::Navigate(url.to_string())
                }));
        }
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown page action failure")
            .to_string();
        Err(CdpError::PageAction(message))
    }

    async fn navigate_to_history_entry(&mut self, entry_id: i64) -> CdpResult<SemanticPage> {
        self.cdp
            .call(
                "Page.navigateToHistoryEntry",
                json!({ "entryId": entry_id }),
            )
            .await?;
        self.wait_for_page_load(Duration::from_secs(2)).await;
        self.extract().await
    }

    async fn history_entry(&mut self, offset: i64) -> CdpResult<i64> {
        let history = self
            .cdp
            .call("Page.getNavigationHistory", json!({}))
            .await?;
        let current_index =
            history
                .get("currentIndex")
                .and_then(Value::as_i64)
                .ok_or(CdpError::MissingField(
                    "Page.getNavigationHistory.currentIndex",
                ))?;
        let target_index = current_index + offset;
        if target_index < 0 {
            return Err(CdpError::NavigationHistory);
        }
        history
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| entries.get(usize::try_from(target_index).ok()?))
            .and_then(|entry| entry.get("id"))
            .and_then(Value::as_i64)
            .ok_or(CdpError::NavigationHistory)
    }

    async fn wait_for_page_load(&mut self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, self.cdp.wait_for_event("Page.loadEventFired")).await;
    }
}

/// Launches Chromium, navigates to a URL, and extracts a semantic page.
///
/// # Errors
///
/// Returns an error if Chromium cannot be launched, `CDP` cannot be reached,
/// navigation fails, or semantic extraction fails.
pub async fn fetch_semantic_page(config: &CdpBackendConfig, url: &str) -> CdpResult<SemanticPage> {
    let mut browser = CdpBrowser::launch(config).await?;
    let result = browser.open_tab(TabId::new("tab-0"), url, None).await;
    let _ = browser.shutdown().await;
    result
}

fn profile_backup_path(profile_dir: &Path) -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let file_name = profile_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("profile");
    profile_dir.with_file_name(format!("{file_name}.crashed-{timestamp}"))
}

fn preserve_crashing_profile(profile_dir: &Path) -> CdpResult<PathBuf> {
    if !profile_dir.exists() {
        trowser_private_files::create_dir_all(profile_dir).map_err(CdpError::ProfileBackup)?;
        return Ok(profile_dir.to_path_buf());
    }
    let mut backup = profile_backup_path(profile_dir);
    let mut suffix = 0_u32;
    while backup.exists() {
        suffix = suffix.saturating_add(1);
        backup = profile_backup_path(profile_dir).with_extension(format!("crashed-{suffix}"));
    }
    std::fs::rename(profile_dir, &backup).map_err(CdpError::ProfileBackup)?;
    trowser_private_files::create_dir_all(profile_dir).map_err(CdpError::ProfileBackup)?;
    Ok(backup)
}

#[cfg(unix)]
fn current_hostname() -> std::io::Result<String> {
    let mut buffer = [0_i8; 256];
    // SAFETY: `buffer` is writable for the supplied length and remains alive for the call.
    if unsafe { libc::gethostname(buffer.as_mut_ptr(), buffer.len()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let bytes = buffer
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| byte.to_ne_bytes()[0])
        .collect::<Vec<_>>();
    String::from_utf8(bytes).map_err(std::io::Error::other)
}

#[cfg(unix)]
fn parse_singleton_owner(owner: &str) -> Option<(&str, u32)> {
    let (hostname, pid) = owner.rsplit_once('-')?;
    Some((hostname, pid.parse().ok()?))
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 performs an existence/permission check and sends no signal.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn recover_stale_profile_ownership(profile_dir: &Path) -> CdpResult<()> {
    let lock_path = profile_dir.join("SingletonLock");
    let owner = match std::fs::read_link(&lock_path) {
        Ok(owner) => owner.to_string_lossy().into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(CdpError::ProfileRecovery(error)),
    };
    let Some((owner_host, owner_pid)) = parse_singleton_owner(&owner) else {
        return Err(CdpError::ProfileInUse(profile_dir.to_path_buf()));
    };
    let hostname = current_hostname().map_err(CdpError::ProfileRecovery)?;
    if owner_host != hostname || process_is_alive(owner_pid) {
        return Err(CdpError::ProfileInUse(profile_dir.to_path_buf()));
    }
    for name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        match std::fs::remove_file(profile_dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(CdpError::ProfileRecovery(error)),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn recover_stale_profile_ownership(_profile_dir: &Path) -> CdpResult<()> {
    Ok(())
}

const DEVTOOLS_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const DEVTOOLS_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Longest wait for the rest of a stopped browser's stderr: a process it started may keep
/// it open.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BROWSER_STDERR_BYTES: usize = 32 * 1024;

type BrowserStderr = Arc<Mutex<Vec<u8>>>;

struct BrowserStderrCapture {
    buffer: BrowserStderr,
    task: JoinHandle<std::io::Result<()>>,
}

/// Starts `binary` on `profile_dir`; `basic`: without the desktop's keyring, which only a
/// profile that never used it survives (see [`keyring`]).
fn launch_browser(
    binary: &Path,
    profile_dir: &Path,
    basic: bool,
    headless: bool,
) -> CdpResult<Child> {
    let mut command = Command::new(binary);
    command
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-sync")
        .arg("--disable-extensions")
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if headless {
        command.arg("--headless=new").arg("--disable-gpu");
    }
    if basic {
        command.arg("--password-store=basic");
    }

    process::spawn(command).map_err(CdpError::Launch)
}

fn capture_browser_stderr(child: &mut Child) -> Option<BrowserStderrCapture> {
    let mut stderr = child.stderr.take()?;
    let buffer = BrowserStderr::default();
    let task_buffer = Arc::clone(&buffer);
    let task = tokio::spawn(async move {
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stderr.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            let mut output = task_buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let remaining = MAX_BROWSER_STDERR_BYTES.saturating_sub(output.len());
            output.extend_from_slice(&chunk[..read.min(remaining)]);
        }
    });
    Some(BrowserStderrCapture { buffer, task })
}

/// What the browser wrote to stderr, read to its end within [`STDERR_DRAIN_TIMEOUT`].
async fn drain_browser_stderr(capture: BrowserStderrCapture) -> BrowserStderr {
    let BrowserStderrCapture { buffer, mut task } = capture;
    if tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
    buffer
}

const BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

async fn request_browser_close(web_socket_url: &str) -> CdpResult<()> {
    let mut connection = CdpConnection::connect(web_socket_url).await?;
    let _ = connection.call("Browser.close", json!({})).await?;
    Ok(())
}

async fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, child.wait()).await.is_ok()
}

async fn terminate_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    let _ = child.wait().await;
}

fn browser_stderr_details(stderr: &BrowserStderr) -> String {
    let message = {
        let output = stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&output).trim().to_string()
    };
    if message.is_empty() {
        String::new()
    } else {
        format!(": {message}")
    }
}

fn read_devtools_port_file(profile_dir: &Path) -> CdpResult<Option<String>> {
    let path = profile_dir.join("DevToolsActivePort");
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CdpError::DevToolsPortIo(error)),
    }
}

fn parse_devtools_port(contents: &str) -> CdpResult<u16> {
    let port = contents
        .lines()
        .next()
        .ok_or_else(|| CdpError::DevToolsPort("missing port".to_string()))?
        .parse::<u16>()
        .map_err(|error| CdpError::DevToolsPort(error.to_string()))?;
    if port == 0 {
        return Err(CdpError::DevToolsPort("port must not be zero".to_string()));
    }
    Ok(port)
}

#[derive(Debug, Deserialize)]
struct DevToolsVersion {
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: String,
}

struct DevToolsEndpoint {
    port: u16,
    browser_web_socket_url: String,
}

/// Waits for the browser's `DevTools` endpoint. The caller adds the browser's stderr to the
/// errors, once it has been read to its end.
async fn wait_for_devtools(
    child: &mut Child,
    profile_dir: &Path,
    previous_devtools_port: Option<&str>,
) -> CdpResult<DevToolsEndpoint> {
    let client = cdp_http_client()?;
    let deadline = Instant::now() + DEVTOOLS_STARTUP_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().map_err(CdpError::Launch)? {
            return Err(CdpError::DevToolsExited {
                status,
                details: String::new(),
            });
        }
        if let Some(contents) = read_devtools_port_file(profile_dir)?
            && previous_devtools_port != Some(contents.as_str())
        {
            let port = parse_devtools_port(&contents)?;
            let url = format!("http://127.0.0.1:{port}/json/version");
            if let Ok(response) = client.get(url).send().await
                && let Ok(response) = response.error_for_status()
                && let Ok(version) = response.json::<DevToolsVersion>().await
            {
                return Ok(DevToolsEndpoint {
                    port,
                    browser_web_socket_url: version.web_socket_debugger_url,
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(CdpError::DevToolsTimeout {
                details: String::new(),
            });
        }
        tokio::time::sleep(DEVTOOLS_POLL_INTERVAL).await;
    }
}

#[derive(Debug, Deserialize)]
struct DevToolsTarget {
    id: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: String,
}

const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

fn cdp_http_client() -> CdpResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(CDP_HTTP_TIMEOUT)
        .build()
        .map_err(CdpError::Http)
}

async fn create_page_target(port: u16) -> CdpResult<DevToolsTarget> {
    let client = cdp_http_client()?;
    let url = format!("http://127.0.0.1:{port}/json/new?about:blank");
    let response = client.put(&url).send().await?;
    response
        .error_for_status()?
        .json::<DevToolsTarget>()
        .await
        .map_err(CdpError::Http)
}

async fn close_page_target(port: u16, target_id: &str) -> CdpResult<()> {
    let client = cdp_http_client()?;
    let url = format!("http://127.0.0.1:{port}/json/close/{target_id}");
    let response = client.get(&url).send().await?;
    response.error_for_status()?;
    Ok(())
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn configure_resource_policy(
    cdp: &mut CdpConnection,
    policy: &CdpResourcePolicy,
) -> CdpResult<()> {
    let blocked_urls = blocked_url_patterns(policy);
    if blocked_urls.is_empty() {
        return Ok(());
    }
    cdp.call("Network.setBlockedURLs", json!({ "urls": blocked_urls }))
        .await?;
    Ok(())
}

fn blocked_url_patterns(policy: &CdpResourcePolicy) -> Vec<&'static str> {
    let mut patterns = Vec::new();
    if policy.block_images {
        patterns.extend([
            "*.png", "*.jpg", "*.jpeg", "*.gif", "*.webp", "*.avif", "*.svg",
        ]);
    }
    if policy.block_media {
        patterns.extend([
            "*.mp4", "*.webm", "*.mov", "*.m4v", "*.mp3", "*.wav", "*.ogg",
        ]);
    }
    if policy.block_fonts {
        patterns.extend(["*.woff", "*.woff2", "*.ttf", "*.otf"]);
    }
    if policy.block_ads {
        patterns.extend([
            "*://*/ads/*",
            "*://*/adservice/*",
            "*doubleclick.net/*",
            "*googlesyndication.com/*",
        ]);
    }
    if policy.block_trackers {
        patterns.extend([
            "*google-analytics.com/*",
            "*googletagmanager.com/*",
            "*facebook.net/*",
            "*hotjar.com/*",
            "*segment.com/*",
        ]);
    }
    patterns
}

enum CdpActionOutcome {
    Clicked,
    Navigate(String),
}

const CDP_CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long events that wait are read at once.
const CATCH_UP_BUDGET: Duration = Duration::from_millis(50);

struct CdpConnection {
    socket: WsStream,
    next_id: u64,
    requests: Requests,
    /// Where what the page logs goes.
    console: Option<TabConsole>,
}

impl CdpConnection {
    async fn connect(ws_url: &str) -> CdpResult<Self> {
        let (socket, _) = tokio_tungstenite::connect_async(ws_url).await?;
        Ok(Self {
            socket,
            next_id: 1,
            requests: Requests::default(),
            console: None,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> CdpResult<Value> {
        let method_name = method.to_string();
        tokio::time::timeout(CDP_CALL_TIMEOUT, self.call_inner(method, params))
            .await
            .map_err(|_| CdpError::OperationTimeout(method_name))?
    }

    async fn call_inner(&mut self, method: &str, params: Value) -> CdpResult<Value> {
        let id = self.send(method, params).await?;
        loop {
            let message = self.receive().await?;
            if message.id == Some(id) {
                return message.into_result(method);
            }
        }
    }

    /// Sends a request and returns the id its answer will have.
    async fn send(&mut self, method: &str, params: Value) -> CdpResult<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.socket
            .send(Message::Text(serde_json::to_string(&request)?.into()))
            .await?;
        Ok(id)
    }

    /// The next answer or event.
    async fn receive(&mut self) -> CdpResult<CdpMessage> {
        while let Some(message) = self.socket.next().await {
            if let Message::Text(text) = message? {
                let message: CdpMessage = serde_json::from_str(&text)?;
                if let Some(method) = message.method.as_deref() {
                    let console = self.console.as_ref();
                    if method.starts_with("Network.") {
                        let event: Value = serde_json::from_str(&text)?;
                        self.requests.note(method, &event["params"]);
                    } else if let Some(console) = console.filter(|_| console::is_wanted(method)) {
                        let event: Value = serde_json::from_str(&text)?;
                        console::note(console, method, &event["params"]);
                    }
                }
                return Ok(message);
            }
        }
        Err(CdpError::MissingField("response"))
    }

    /// Takes in the events that have come already. (Nobody reads them while the page idles.)
    async fn catch_up(&mut self) -> CdpResult<()> {
        let started = Instant::now();
        // (A page may log faster than this reads.)
        while started.elapsed() < CATCH_UP_BUDGET {
            match tokio::time::timeout(Duration::ZERO, self.receive()).await {
                Ok(event) => event?,
                Err(_) => break,
            };
        }
        Ok(())
    }

    async fn wait_for_event(&mut self, method: &str) -> CdpResult<()> {
        let method_name = method.to_string();
        tokio::time::timeout(CDP_CALL_TIMEOUT, self.wait_for_event_inner(method))
            .await
            .map_err(|_| CdpError::OperationTimeout(method_name))?
    }

    async fn wait_for_event_inner(&mut self, method: &str) -> CdpResult<()> {
        while self.receive().await?.method.as_deref() != Some(method) {}
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct CdpMessage {
    id: Option<u64>,
    method: Option<String>,
    result: Option<Value>,
    error: Option<Value>,
}

impl CdpMessage {
    /// What `method` was answered with.
    fn into_result(self, method: &str) -> CdpResult<Value> {
        self.error.map_or_else(
            || Ok(self.result.unwrap_or(Value::Null)),
            |error| {
                Err(CdpError::Method {
                    method: method.to_string(),
                    message: error.to_string(),
                })
            },
        )
    }
}

fn runtime_exception_message(result: &Value) -> Option<String> {
    let details = result.get("exceptionDetails")?;
    details
        .get("exception")
        .and_then(|exception| exception.get("description"))
        .and_then(Value::as_str)
        .or_else(|| details.get("text").and_then(Value::as_str))
        .or_else(|| {
            details
                .get("exception")
                .and_then(|exception| exception.get("value"))
                .and_then(Value::as_str)
        })
        .map(ToString::to_string)
}

fn is_transient_runtime_evaluate_error(error: &CdpError) -> bool {
    match error {
        CdpError::MissingField("Runtime.evaluate.result.value") => true,
        CdpError::Extraction(message) | CdpError::Method { message, .. } => {
            is_transient_runtime_message(message)
        }
        _ => false,
    }
}

fn is_transient_runtime_message(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("context")
        || message.contains("destroy")
        || message.contains("navigat")
        || message.contains("execution")
}

fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(input.len().saturating_mul(3) / 4);
    let mut buffer = 0u32;
    let mut bits = 0u8;
    for byte in input
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
    {
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a' + 26),
            b'0'..=b'9' => u32::from(byte - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(output)
}

fn activate_action_js(action_id: &ActionId) -> CdpResult<String> {
    let action_id = serde_json::to_string(action_id.as_str())?;
    Ok(format!(
        r"
(() => {{
  const el = window.__trowserActions && window.__trowserActions[{action_id}];
  if (!el) return {{ ok: false, error: 'unknown action id' }};
  const anchor = el.closest && el.closest('a[href]');
  if (anchor && anchor.href) {{
    const targetUrl = new URL(anchor.href, location.href);
    const currentUrl = new URL(location.href);
    if (targetUrl.origin === currentUrl.origin && targetUrl.pathname === currentUrl.pathname && targetUrl.search === currentUrl.search && targetUrl.hash) {{
      const rawId = decodeURIComponent(targetUrl.hash.slice(1));
      const target = document.getElementById(rawId) || document.querySelector(`[name='${{CSS.escape(rawId)}}']`);
      if (target) target.scrollIntoView();
      history.pushState(null, '', targetUrl.href);
      return {{ ok: true }};
    }}
    return {{ ok: true, navigate: targetUrl.href }};
  }}
  if (el instanceof HTMLMediaElement) {{
    el.focus();
    if (el.paused) {{
      const played = el.play();
      if (played && typeof played.catch === 'function') played.catch(() => {{}});
    }} else {{
      el.pause();
    }}
    return {{ ok: true }};
  }}
  if (el.tagName && el.tagName.toLowerCase() === 'summary') {{
    const details = el.closest('details');
    if (details) details.open = !details.open;
    return {{ ok: true }};
  }}
  if (el.tagName && el.tagName.toLowerCase() === 'details') {{
    el.open = !el.open;
    return {{ ok: true }};
  }}
  el.focus();
  el.click();
  return {{ ok: true }};
}})()
"
    ))
}

fn input_text_action_js(action_id: &ActionId, text: &str) -> CdpResult<String> {
    let action_id = serde_json::to_string(action_id.as_str())?;
    let text = serde_json::to_string(text)?;
    Ok(format!(
        r"
(() => {{
  const el = window.__trowserActions && window.__trowserActions[{action_id}];
  if (!el) return {{ ok: false, error: 'unknown action id' }};
  const tag = el.tagName.toLowerCase();
  if (tag === 'select') {{
    const value = {text};
    const option = Array.from(el.options).find((item) => item.value === value || item.text === value);
    if (!option) return {{ ok: false, error: 'no matching select option' }};
    el.value = option.value;
  }} else if ('value' in el) {{
    el.value = {text};
  }} else {{
    return {{ ok: false, error: 'control does not accept text' }};
  }}
  el.focus();
  el.dispatchEvent(new Event('input', {{ bubbles: true }}));
  el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return {{ ok: true }};
}})()
"
    ))
}

fn default_browser_candidates() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        vec![
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".to_string(),
            "/Applications/Chromium.app/Contents/MacOS/Chromium".to_string(),
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser".to_string(),
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".to_string(),
            "google-chrome".to_string(),
            "chromium".to_string(),
            "brave".to_string(),
            "microsoft-edge".to_string(),
        ]
    }
    #[cfg(target_os = "windows")]
    {
        vec![
            "chrome.exe".to_string(),
            "chromium.exe".to_string(),
            "brave.exe".to_string(),
            "msedge.exe".to_string(),
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        vec![
            "google-chrome".to_string(),
            "google-chrome-stable".to_string(),
            "chromium".to_string(),
            "chromium-browser".to_string(),
            "brave-browser".to_string(),
            "microsoft-edge".to_string(),
        ]
    }
}

fn find_on_path(candidate: &str) -> Option<PathBuf> {
    let path = PathBuf::from(candidate);
    if path.is_absolute() && path.exists() {
        return Some(path);
    }

    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        let path = dir.join(candidate);
        path.exists().then_some(path)
    })
}

impl BrowserBackend for CdpBackend {
    fn capabilities(&self) -> BrowserCapabilities {
        BrowserCapabilities {
            console: true,
            ..BrowserCapabilities::default()
        }
    }

    fn navigate(&mut self, _request: NavigateRequest) -> BrowserResult<()> {
        Err(BrowserError::NotConnected)
    }

    fn extract_page(
        &mut self,
        tab_id: &trowser_session_models::TabId,
    ) -> BrowserResult<ExtractedPage> {
        Ok(ExtractedPage {
            tab_id: tab_id.clone(),
            page: SemanticPage {
                url: String::new(),
                title: "CDP backend requires async daemon extraction".to_string(),
                ..SemanticPage::default()
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use super::{
        BrowserStderr, CdpError, MAX_BROWSER_STDERR_BYTES, browser_stderr_details,
        capture_browser_stderr, current_hostname, parse_devtools_port, preserve_crashing_profile,
        recover_stale_profile_ownership,
    };

    #[test]
    fn parses_dynamic_devtools_port() {
        assert_eq!(
            parse_devtools_port("9222\n/devtools/browser/id\n").unwrap(),
            9222
        );
    }

    #[test]
    fn rejects_invalid_dynamic_devtools_port() {
        assert!(matches!(
            parse_devtools_port("not-a-port\n"),
            Err(CdpError::DevToolsPort(_))
        ));
        assert!(matches!(
            parse_devtools_port("0\n"),
            Err(CdpError::DevToolsPort(_))
        ));
    }

    #[test]
    fn formats_browser_stderr_for_errors() {
        let stderr = BrowserStderr::default();
        stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(b"profile is already in use\n");
        assert_eq!(
            browser_stderr_details(&stderr),
            ": profile is already in use"
        );
    }

    #[test]
    fn preserves_crashing_profile_before_recovery() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("default");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("Cookies"), b"preserve me").unwrap();

        let backup = preserve_crashing_profile(&profile).unwrap();

        assert!(profile.is_dir());
        assert_eq!(
            std::fs::read(backup.join("Cookies")).unwrap(),
            b"preserve me"
        );
    }

    #[test]
    fn recovers_provably_stale_local_profile_ownership() {
        let profile = tempfile::tempdir().unwrap();
        let owner = format!("{}-{}", current_hostname().unwrap(), u32::MAX);
        #[cfg(unix)]
        std::os::unix::fs::symlink(owner, profile.path().join("SingletonLock")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("cookie", profile.path().join("SingletonCookie")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("socket", profile.path().join("SingletonSocket")).unwrap();

        recover_stale_profile_ownership(profile.path()).unwrap();

        assert!(!profile.path().join("SingletonLock").exists());
        assert!(!profile.path().join("SingletonCookie").exists());
        assert!(!profile.path().join("SingletonSocket").exists());
    }

    #[test]
    fn does_not_recover_live_local_profile_ownership() {
        let profile = tempfile::tempdir().unwrap();
        let owner = format!("{}-{}", current_hostname().unwrap(), std::process::id());
        #[cfg(unix)]
        std::os::unix::fs::symlink(owner, profile.path().join("SingletonLock")).unwrap();

        assert!(matches!(
            recover_stale_profile_ownership(profile.path()),
            Err(CdpError::ProfileInUse(_))
        ));
        assert!(std::fs::symlink_metadata(profile.path().join("SingletonLock")).is_ok());
    }

    #[tokio::test]
    async fn reports_child_liveness() {
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut browser = super::CdpBrowser {
            child,
            browser_web_socket_url: "ws://127.0.0.1:1".to_string(),
            _profile: None,
            port: 1,
            resource_policy: super::CdpResourcePolicy::default(),
            pages: std::collections::BTreeMap::new(),
            sending: super::Sending::new(false),
            consoles: super::ConsoleStore::default(),
        };
        assert!(browser.is_running().unwrap());
        browser.shutdown().await.unwrap();
        assert!(!browser.is_running().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_early_browser_exit_with_bounded_stderr() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let error = launch_fake_browser("echo 'profile is already in use' >&2\nexit 12").await;

        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            matches!(
                &error,
                CdpError::DevToolsExited { details, .. }
                    if details.contains("profile is already in use")
            ),
            "{error}"
        );
    }

    /// Launches a fake browser running `script` in a temporary profile.
    #[cfg(unix)]
    async fn launch_fake_browser(script: &str) -> CdpError {
        launch_fake_browser_on(script, None).await
    }

    /// Launches a fake browser running `script` on `profile_dir` (`None`: a temporary one).
    #[cfg(unix)]
    async fn launch_fake_browser_on(
        script: &str,
        profile_dir: Option<std::path::PathBuf>,
    ) -> CdpError {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let browser = directory.path().join("fake-chromium");
        // Another process writes it: a child some other test starts while this one has the
        // file open for writing would keep it open, and running it would fail (`ETXTBSY`).
        let written = std::process::Command::new("sh")
            .args(["-c", "printf '%s' \"$1\" > \"$0\""])
            .arg(&browser)
            .arg(format!("#!/bin/sh\n{script}\n"))
            .status()
            .unwrap();
        assert!(written.success());
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::CdpBrowser::launch(&super::CdpBackendConfig {
            browser_binary: Some(browser),
            profile_dir,
            ..super::CdpBackendConfig::default()
        })
        .await
        .expect_err("browser should exit before DevTools is ready")
    }

    /// Temporary and new profiles do not wait for the desktop's keyring; one that was there
    /// still uses it, or its cookies would be lost.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_new_profiles_do_without_the_keyring() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("launches");
        let script = format!("echo \"$@\" >> '{}'\nexit 12", log.display());
        // Whether each launch did without. (Each profile is started twice: the browser exits,
        // so the profile is set aside for a new one.)
        let launches = async |profile| {
            let _ = std::fs::remove_file(&log);
            launch_fake_browser_on(&script, profile).await;
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .map(|line| line.contains("--password-store=basic"))
                .collect::<Vec<_>>()
        };
        assert_eq!(launches(None).await, [true]);
        let new = directory.path().join("profiles/new");
        assert_eq!(launches(Some(new.clone())).await, [true, true]);
        // Used since then.
        std::fs::write(new.join("Local State"), "{}").unwrap();
        assert_eq!(launches(Some(new)).await, [true, true]);
        let old = directory.path().join("profiles/old");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("Local State"), "{}").unwrap();
        assert_eq!(launches(Some(old)).await, [false, true]);
    }

    /// Others can read neither kind of profile.
    #[cfg(unix)]
    #[tokio::test]
    async fn profiles_are_private() {
        let show_mode = "for arg; do case $arg in --user-data-dir=*) ls -ld \"${arg#*=}\" >&2;; \
                         esac; done\nexit 12";
        let directory = tempfile::tempdir().unwrap();
        for profile in [None, Some(directory.path().join("profiles/kept"))] {
            let shown = launch_fake_browser_on(show_mode, profile).await.to_string();
            assert!(shown.contains("drwx------"), "{shown}");
        }
    }

    /// The exit is seen before the error text arrives: a descendant writes it later.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_early_exit_reports_stderr_written_after_it() {
        let error =
            launch_fake_browser("(sleep 0.3; echo 'profile is already in use' >&2) &\nexit 12")
                .await;
        assert!(
            matches!(
                &error,
                CdpError::DevToolsExited { details, .. }
                    if details.contains("profile is already in use")
            ),
            "{error}"
        );
    }

    /// A descendant that keeps the browser's stderr open does not hang the launch.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_early_exit_does_not_wait_for_descendants_holding_stderr() {
        let started = std::time::Instant::now();
        let error = launch_fake_browser("echo 'crashed' >&2\nsleep 20 &\nexit 12").await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(
            matches!(
                &error,
                CdpError::DevToolsExited { details, .. } if details.contains("crashed")
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn browser_stderr_capture_is_bounded() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "head -c {} /dev/zero >&2",
                MAX_BROWSER_STDERR_BYTES * 2
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("test shell should launch");
        let capture = capture_browser_stderr(&mut child).expect("stderr should be piped");
        child.wait().await.expect("test shell should exit");
        capture
            .task
            .await
            .expect("capture task should join")
            .unwrap();
        assert_eq!(
            capture
                .buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            MAX_BROWSER_STDERR_BYTES
        );
    }
}
