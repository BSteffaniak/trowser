#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Daemon runtime for trowser.

mod console;
mod lifecycle;
mod loading;
mod settle;
mod visual;
mod windows;

pub use lifecycle::STOP_TIMEOUT;

use lifecycle::{Lifecycle, SessionFile};
use visual::RevealMatch;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use trowser_browser::ConsoleStore;
use trowser_browser_cdp::{CdpBackendConfig, CdpBrowser, CdpError, CdpResourcePolicy};
use trowser_browser_native::{
    Activation, FetchLimits, HistoryMode, HttpCacheFiles, IsolationMode, NativeBackendConfig,
    NativeBrowser, NativeError, NetworkWake, PrivateNetworkRule, ProfileCookies, ScriptLimits,
    SubresourcePolicy, page_is_empty,
};
use trowser_config::{
    BackendSelection, BrowserConfig, ConfigPaths, IsolationConfig, TROWSER_DAEMON_READY_FILE_ENV,
    TrowserConfig,
};
use trowser_ipc::{
    BackendPreference, ClientHello, NATIVE_FALLBACK_TIMEOUT, OPEN_TIMEOUT, PROTOCOL_VERSION,
    ProtocolCapabilities, Request, Response, ServerHello, ServerStatus, ViewportHint,
};
use trowser_render::{
    Block, BlockId, BlockKind, PageNotice, SemanticPage, SemanticRegion, SemanticViewport,
    sanitize_page,
};
use trowser_session_models::{
    ActionId, SessionSnapshot, TabBackend, TabHistory, TabId, TabSummary,
};

/// Daemon errors.
#[derive(Debug, Error)]
pub enum ServerError {
    /// I/O operation failed.
    #[error("daemon I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// IPC encoding or decoding failed.
    #[error("daemon codec failed: {0}")]
    Codec(#[from] bmux_codec::Error),
}

/// Result alias for daemon operations.
pub type ServerResult<T> = Result<T, ServerError>;

/// The backend a tab runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabEngine {
    /// Chromium over CDP.
    Cdp,
    /// The native `bmux_html` backend hosted in the daemon.
    Native,
}

impl TabEngine {
    /// The session-file name of this engine.
    const fn backend(self) -> TabBackend {
        match self {
            Self::Cdp => TabBackend::Cdp,
            Self::Native => TabBackend::Native,
        }
    }

    /// The engine a restored tab runs on: the one it was saved with, or one
    /// chosen for its URL when the session predates recorded backends. A
    /// native tab whose backend was chosen automatically moves to CDP in a
    /// build without the native engine. Returns the engine and whether it
    /// may still fall back to CDP.
    fn restored(
        browser: &BrowserConfig,
        tab: &TabSummary,
        native_available: bool,
    ) -> Option<(Self, bool)> {
        match tab.backend? {
            TabBackend::Native if native_available || !tab.backend_fallback => Some((
                Self::Native,
                tab.backend_fallback && browser.native_fallback,
            )),
            TabBackend::Cdp | TabBackend::Native => Some((Self::Cdp, false)),
        }
    }

    /// The engine for a new tab on `url` under `selection` in this build.
    fn select(browser: &BrowserConfig, selection: BackendSelection, url: &str) -> Self {
        Self::select_with(browser, selection, url, NATIVE_ENGINE)
    }

    /// The engine for a new tab on `url` under `selection`. `Auto` picks the
    /// native backend for local files; for `http(s)` it follows the site
    /// overrides in `browser.sites`, then uses the native backend when
    /// `native_available`. Other schemes go to CDP.
    fn select_with(
        browser: &BrowserConfig,
        selection: BackendSelection,
        url: &str,
        native_available: bool,
    ) -> Self {
        match selection {
            BackendSelection::Native => Self::Native,
            BackendSelection::Cdp => Self::Cdp,
            BackendSelection::Auto if is_local_target(url) => Self::Native,
            BackendSelection::Auto => {
                let Some(host) = http_host(url) else {
                    return Self::Cdp;
                };
                match browser.site_backend(host) {
                    Some(BackendSelection::Native) => Self::Native,
                    Some(BackendSelection::Auto) | None if native_available => Self::Native,
                    Some(BackendSelection::Cdp | BackendSelection::Auto) | None => Self::Cdp,
                }
            }
        }
    }
}

/// Who wants a page opened in Chromium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// The native engine could not show it. Not tried on a Chromium that is known to hold its
    /// requests back.
    Automatic,
    /// The user: tried whatever happened before.
    Asked,
}

/// Which settings let a page's scripts into private networks, for the page's console.
const PRIVATE_NETWORK_HINT: &str = "To allow it, add \"HOST\" to private_network_sites under \
    [network] in trowser's config, or set block_private_networks = false for all pages.";

/// Whether this build includes the native engine.
const NATIVE_ENGINE: bool = cfg!(feature = "native");

/// The host of an `http(s)` URL.
fn http_host(url: &str) -> Option<&str> {
    let url = url.trim();
    let rest = ["http://", "https://"].iter().find_map(|scheme| {
        url.get(..scheme.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
            .map(|_| &url[scheme.len()..])
    })?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if host.starts_with('[') {
        host.split_inclusive(']').next()?
    } else {
        host.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

/// A URL typed without a scheme: an existing local path stays as it is, and
/// anything that looks like a host (`example.com/docs`) gets `https://`.
fn normalize_target(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.contains("://") || has_scheme(trimmed) || is_local_target(trimmed) {
        return trimmed.to_string();
    }
    let host = trimmed.split(['/', '?', '#']).next().unwrap_or_default();
    let name = host.split(':').next().unwrap_or_default();
    let hostlike = !trimmed.contains(char::is_whitespace)
        && (name.contains('.') || name.eq_ignore_ascii_case("localhost"));
    if hostlike {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// Whether `text` starts with a URL scheme (`about:`, `data:`), not a
/// `host:port`.
fn has_scheme(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once(':') else {
        return false;
    };
    scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !rest.starts_with(|ch: char| ch.is_ascii_digit())
}

/// Whether `url` names a local document: a `file:` URL, or a path (no scheme)
/// that exists.
fn is_local_target(url: &str) -> bool {
    let url = url.trim();
    url.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
        || (!url.contains("://") && !url.is_empty() && Path::new(url).exists())
}

const fn backend_selection(preference: BackendPreference) -> BackendSelection {
    match preference {
        BackendPreference::Cdp => BackendSelection::Cdp,
        BackendPreference::Native => BackendSelection::Native,
        BackendPreference::Auto => BackendSelection::Auto,
    }
}

/// A tab operation failure on either backend.
#[derive(Debug, Error)]
enum TabError {
    #[error(transparent)]
    Cdp(#[from] CdpError),
    #[error(transparent)]
    Native(#[from] NativeError),
    /// The tab was closed, or the daemon stops: there is nothing to show any more.
    #[error("{0}")]
    Interrupted(String),
    #[error("{0}")]
    Other(String),
}

type TabResult<T> = Result<T, TabError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabLifecycle {
    Awake,
    Sleeping,
}

impl TabLifecycle {
    const fn is_sleeping(self) -> bool {
        matches!(self, Self::Sleeping)
    }
}

#[derive(Debug, Clone)]
struct TabEntry {
    url: String,
    title: String,
    cached_page: Option<SemanticPage>,
    lifecycle: TabLifecycle,
    last_active_seq: u64,
    engine: TabEngine,
    /// Visual-mode input changed the document since `cached_page` was
    /// extracted.
    semantic_stale: bool,
    /// A notice of the page that no client has seen yet.
    notice: Option<PageNotice>,
}

impl TabEntry {
    fn awake_from_page(page: SemanticPage, last_active_seq: u64, engine: TabEngine) -> Self {
        Self {
            url: page.url.clone(),
            title: page.title.clone(),
            cached_page: Some(page),
            lifecycle: TabLifecycle::Awake,
            last_active_seq,
            engine,
            semantic_stale: false,
            notice: None,
        }
    }

    fn sleeping_from_summary(tab: &TabSummary, last_active_seq: u64, engine: TabEngine) -> Self {
        Self {
            url: tab.url.clone(),
            title: tab.title.clone(),
            cached_page: None,
            lifecycle: TabLifecycle::Sleeping,
            last_active_seq,
            engine,
            semantic_stale: false,
            notice: None,
        }
    }

    /// Whether a client that shows pages at `viewport` needs a new extraction (or load).
    fn needs_refresh(&self, viewport: Option<SemanticViewport>) -> bool {
        let Some(page) = &self.cached_page else {
            return true;
        };
        if self.lifecycle.is_sleeping() {
            return true;
        }
        // An error page looks the same at any size. Refreshing it would load the page it is
        // about again, and wait for that as long as the first time.
        if page.failed {
            return self.semantic_stale;
        }
        self.semantic_stale || viewport.is_some_and(|viewport| page.viewport != Some(viewport))
    }

    fn update_page(&mut self, mut page: SemanticPage, last_active_seq: u64) {
        // A page extracted again is still the one its notice is about, until it shows
        // something.
        if page.notice.is_none() && self.engine == TabEngine::Native && page_is_empty(&page) {
            page.notice = self
                .cached_page
                .as_mut()
                .filter(|cached| cached.url == page.url)
                .and_then(|cached| cached.notice.take());
        }
        self.url.clone_from(&page.url);
        self.title.clone_from(&page.title);
        self.cached_page = Some(page);
        self.lifecycle = TabLifecycle::Awake;
        self.semantic_stale = false;
        self.notice = None;
        self.last_active_seq = last_active_seq;
    }

    /// Notes what a tick did to the page.
    fn ticked(&mut self, changed: bool, notice: Option<PageNotice>) {
        self.semantic_stale |= changed;
        if notice.is_some() {
            self.notice = notice;
        }
    }

    /// What a client that shows the page's layout, not its [`SemanticPage`], should be told of
    /// it now. `new`: the client has not seen the page before.
    fn untold_notice(&mut self, new: bool) -> Option<String> {
        let of_page = || self.cached_page.as_ref()?.notice.clone().filter(|_| new);
        let notice = self.notice.take().or_else(of_page)?;
        Some(format!("{}. {}", notice.title, notice.detail))
    }
}

#[derive(Debug, Clone, Default)]
struct ServerState {
    tabs: BTreeMap<TabId, TabEntry>,
    /// Tabs whose first page is still loading (not in `tabs` yet).
    loading: BTreeMap<TabId, loading::LoadingTab>,
    /// Native tabs whose page is there while more of it loads, and which load of the tab that
    /// is.
    finishing: BTreeMap<TabId, u64>,
    active_tab: Option<TabId>,
    next_tab_id: u64,
    activity_seq: u64,
    canceled_requests: BTreeSet<String>,
    /// Native tabs whose backend was chosen automatically, which move to
    /// CDP when the native engine cannot show a page.
    auto_tabs: BTreeSet<TabId>,
    /// The visual frame last sent per native tab.
    visual: BTreeMap<TabId, visual::VisualBase>,
    next_visual_generation: u64,
    /// What clients wait for that show a tab in visual mode.
    news: visual::news::News,
    /// The native tab a client shows in visual mode, whose timers and
    /// animation frames the daemon keeps running while it is active.
    visual_focus: Option<visual::VisualFocus>,
    /// Activations timers requested per tab, carried out at its next visual
    /// request.
    visual_pending: BTreeMap<TabId, Vec<trowser_ipc::layout::Activation>>,
    /// The row at which the view of a page starts that a tab came back to, until a client was
    /// told.
    show_at: BTreeMap<TabId, u32>,
    /// Whether the client that had a page load last shows pages in a view that scrolls.
    is_viewed: bool,
    /// Until when each tab keeps being polled after visual input, so work the
    /// input started without a timer (a script's `fetch`, say) is ticked and
    /// shown.
    visual_settle: BTreeMap<TabId, std::time::Instant>,
    /// Tabs by the window name a `target` link or `window.open` gave them.
    window_names: BTreeMap<String, TabId>,
    /// Native tabs told they are hidden (background tabs, ticked slowly).
    hidden_tabs: BTreeSet<TabId>,
    /// Linked windows (a tab and the one it opened without `noopener`): each side's
    /// (tab, window handle in its page) to the other's (see `windows`).
    window_links: BTreeMap<(TabId, u64), (TabId, u64)>,
}

impl ServerState {
    const fn next_activity_seq(&mut self) -> u64 {
        let seq = self.activity_seq;
        self.activity_seq = self.activity_seq.saturating_add(1);
        seq
    }

    /// Stores a tab's page and makes the tab the active one; `engine` sets the backend of a
    /// new tab (CDP when `None`) or switches an existing one.
    fn show_page(&mut self, tab_id: TabId, page: SemanticPage, engine: Option<TabEngine>) {
        let seq = self.next_activity_seq();
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            if let Some(engine) = engine {
                tab.engine = engine;
            }
            tab.update_page(page, seq);
        } else {
            self.tabs.insert(
                tab_id.clone(),
                TabEntry::awake_from_page(page, seq, engine.unwrap_or(TabEngine::Cdp)),
            );
        }
        self.tab_changed(&tab_id);
        self.active_tab = Some(tab_id);
    }
}

/// Daemon runtime state.
#[derive(Debug, Clone)]
pub struct TrowserServer {
    paths: ConfigPaths,
    config: TrowserConfig,
    state: Arc<Mutex<ServerState>>,
    browser: Arc<Mutex<Option<CdpBrowser>>>,
    /// The native backend, created on first use.
    native: Arc<Mutex<Option<Arc<NativeBrowser>>>>,
    /// The browser profile's cookie jar (persisted in the profile's state
    /// directory unless the profile is temporary or private), shared by
    /// every native navigation and page fetch.
    cookies: Arc<ProfileCookies>,
    lifecycle: Lifecycle,
    session_file: SessionFile,
    /// Wakes the visual-mode timer ticker; it is started on first use.
    ticker: Arc<visual::VisualTicker>,
    /// Tells pages that load or settle what came from the network.
    arrivals: settle::Arrivals,
    /// Tells pages that just loaded that a client has seen how they look.
    looks: settle::Arrivals,
    /// Whether pages that were kept for long are being looked for.
    forgetting: Arc<std::sync::atomic::AtomicBool>,
    /// Ends the wait for a page that settles when its tab closes.
    closing: settle::Closing,
    /// What the pages of each tab logged. (Only in memory: pages log private things.)
    consoles: ConsoleStore,
}

impl TrowserServer {
    /// Creates a daemon runtime.
    #[must_use]
    pub fn new(paths: ConfigPaths, config: TrowserConfig) -> Self {
        let cookies = Arc::new(match config.browser.profile.as_str() {
            "temporary" | "private" => ProfileCookies::in_memory(),
            profile => ProfileCookies::open(paths.cookie_file(profile)),
        });
        Self {
            cookies,
            paths,
            config,
            state: Arc::new(Mutex::new(ServerState::default())),
            browser: Arc::new(Mutex::new(None)),
            native: Arc::new(Mutex::new(None)),
            lifecycle: Lifecycle::default(),
            session_file: SessionFile::default(),
            ticker: Arc::default(),
            arrivals: settle::Arrivals::default(),
            looks: settle::Arrivals::default(),
            forgetting: Arc::default(),
            closing: settle::Closing::default(),
            consoles: ConsoleStore::default(),
        }
    }

    /// Returns current daemon status.
    #[must_use]
    pub fn status(&self) -> ServerStatus {
        ServerStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            runtime_name: self.paths.runtime_name().to_string(),
        }
    }

    /// Returns currently supported protocol capabilities.
    #[must_use]
    pub const fn capabilities() -> ProtocolCapabilities {
        ProtocolCapabilities {
            semantic_snapshots: true,
            tabs: true,
            navigation: true,
            media_elements: true,
            image_previews: true,
            native_backend: cfg!(feature = "native"),
            visual_frames: cfg!(feature = "native"),
        }
    }

    /// Returns daemon paths.
    #[must_use]
    pub const fn paths(&self) -> &ConfigPaths {
        &self.paths
    }

    #[cfg(unix)]
    async fn handle_stream(&self, mut stream: tokio::net::UnixStream) -> ServerResult<()> {
        let request: Request = read_message(&mut stream).await?;
        let waits = matches!(request, Request::VisualWait { .. });
        let response = tokio::select! {
            response = self.handle_request(request) => response,
            // A client that no longer wants to know closes the connection.
            () = closed(&stream), if waits => return Ok(()),
        };
        write_message(&mut stream, &response).await
    }

    async fn handle_request(&self, request: Request) -> Response {
        if let Some((viewport, is_of_page)) = client_view(&request) {
            self.state.lock().await.is_viewed = viewport.scroll_row.is_some();
            if let Some(row) = viewport.scroll_row.filter(|_| is_of_page) {
                self.note_scroll(row).await;
            }
        }
        self.answer(request).await
    }

    async fn answer(&self, request: Request) -> Response {
        match request {
            Request::Hello(hello) => Self::handle_hello(&hello),
            Request::Status => Response::Status(self.status()),
            Request::Open {
                url,
                viewport,
                backend,
            } => self.handle_open(url, viewport, backend).await,
            Request::Navigate {
                request_id,
                url,
                viewport,
                backend,
            } => {
                self.handle_navigate(request_id, url, viewport, backend)
                    .await
            }
            Request::NavigateActive { url, viewport } => {
                self.handle_navigate_active(url, viewport).await
            }
            Request::Cancel { request_id } => self.handle_cancel(request_id).await,
            Request::SwitchTab { tab_id } => self.handle_switch_tab(tab_id).await,
            Request::CloseTab { tab_id } => self.handle_close_tab(tab_id).await,
            Request::NextTab => self.handle_next_tab().await,
            Request::PreviousTab => self.handle_previous_tab().await,
            Request::ActiveSnapshot { viewport } => self.handle_active_snapshot(viewport).await,
            Request::Reload { viewport } => self.handle_reload(viewport).await,
            Request::Back { viewport } => self.handle_back(viewport).await,
            Request::Forward { viewport } => self.handle_forward(viewport).await,
            Request::ScrollTo { y_px, viewport } => self.handle_scroll_to(y_px, viewport).await,
            Request::ActivateAction {
                action_id,
                viewport,
            } => self.handle_activate_action(action_id, viewport).await,
            Request::InputTextAction {
                action_id,
                text,
                viewport,
            } => {
                self.handle_input_text_action(action_id, text, viewport)
                    .await
            }
            Request::ClickControl { control_id } => self.handle_click_control(control_id).await,
            Request::InputText { control_id, text } => {
                self.handle_input_text(control_id, text).await
            }
            Request::ListTabs => Response::Tabs(self.snapshot().await),
            Request::SaveSession => self.handle_save_session().await,
            Request::RestoreSession => self.handle_restore_session().await,
            Request::ClearSession => self.handle_clear_session().await,
            Request::FollowLink { link_id, viewport } => {
                self.handle_follow_link(link_id, viewport).await
            }
            Request::Snapshot { tab_id, viewport } => self.handle_snapshot(&tab_id, viewport).await,
            Request::Shutdown => {
                self.lifecycle.stop();
                Response::Ok
            }
            Request::VisualSnapshot {
                viewport,
                base,
                find,
                images,
            } => {
                self.handle_visual_snapshot(viewport, base, find, images)
                    .await
            }
            Request::VisualInput {
                events,
                viewport,
                base,
                find,
                images,
            } => {
                self.handle_visual_input(events, viewport, base, find, images)
                    .await
            }
            request @ Request::VisualRevealMatch { .. } => self.reveal_request(request).await,
            Request::Print { tab_id, settings } => self.handle_print(tab_id, settings).await,
            Request::Settle {
                tab_id,
                max_wait_ms,
            } => self.handle_settle(tab_id, max_wait_ms).await,
            Request::VisualWait {
                tab_id,
                frame,
                max_wait_ms,
            } => {
                let max_wait = Duration::from_millis(u64::from(max_wait_ms));
                self.handle_visual_wait(&tab_id, frame, max_wait).await
            }
            Request::Console {
                tab_id,
                after,
                limit,
            } => self.handle_console(tab_id, after, limit).await,
            Request::ClearConsole { tab_id } => self.handle_clear_console(tab_id).await,
        }
    }

    /// [`Request::VisualRevealMatch`] answered.
    async fn reveal_request(&self, request: Request) -> Response {
        let Request::VisualRevealMatch {
            viewport,
            base,
            find,
            context,
            source,
            images,
        } = request
        else {
            return Response::Error {
                message: "not a reveal request".to_string(),
            };
        };
        self.handle_visual_reveal_match(
            viewport,
            base,
            RevealMatch {
                find,
                context,
                source,
            },
            images,
        )
        .await
    }

    fn handle_hello(hello: &ClientHello) -> Response {
        if hello.protocol_version != PROTOCOL_VERSION {
            return Response::Error {
                message: format!(
                    "unsupported protocol version {} (server supports {PROTOCOL_VERSION})",
                    hello.protocol_version
                ),
            };
        }

        Response::Hello(ServerHello {
            protocol_version: PROTOCOL_VERSION,
            capabilities: Self::capabilities(),
        })
    }

    async fn handle_open(
        &self,
        url: String,
        viewport: Option<ViewportHint>,
        backend: Option<BackendPreference>,
    ) -> Response {
        self.open_url(url, None, viewport, backend, None).await
    }

    async fn handle_navigate(
        &self,
        request_id: String,
        url: String,
        viewport: Option<ViewportHint>,
        backend: Option<BackendPreference>,
    ) -> Response {
        self.open_url(url, Some(request_id), viewport, backend, None)
            .await
    }

    /// Navigate the active tab (an omnibox entry), or open a tab when none
    /// is active.
    async fn handle_navigate_active(
        &self,
        url: String,
        viewport: Option<ViewportHint>,
    ) -> Response {
        let Some(tab_id) = self.active_tab_id().await else {
            return self.open_url(url, None, viewport, None, None).await;
        };
        self.navigate_and_store(tab_id, &normalize_target(&url), viewport)
            .await
    }

    /// Navigates `tab_id` to `url` and shows what came of it, unless the tab is gone.
    async fn navigate_and_store(
        &self,
        tab_id: TabId,
        url: &str,
        viewport: Option<ViewportHint>,
    ) -> Response {
        let viewport = viewport.map(ViewportHint::semantic_viewport);
        let page = self.navigate_tab(&tab_id, url, viewport).await;
        self.store_loaded(tab_id, url, page).await
    }

    /// Shows what loading `url` in `tab_id` came to, unless the tab is gone.
    async fn store_loaded(
        &self,
        tab_id: TabId,
        url: &str,
        page: TabResult<SemanticPage>,
    ) -> Response {
        let page = match page {
            Ok(page) => page,
            Err(TabError::Interrupted(message)) => return Response::Error { message },
            Err(error) => error_page(url, &error.to_string()),
        };
        self.store_page(tab_id, page).await
    }

    async fn open_url(
        &self,
        url: String,
        request_id: Option<String>,
        viewport: Option<ViewportHint>,
        backend: Option<BackendPreference>,
        from: Option<&TabId>,
    ) -> Response {
        if let Some(request_id) = request_id.as_ref()
            && self.is_request_canceled(request_id).await
        {
            return Response::Error {
                message: format!("request {request_id} canceled"),
            };
        }
        if let Some(max_tabs) = self.config.resources.max_tabs
            && self.open_tab_count().await >= max_tabs
        {
            return Response::Error {
                message: format!("maximum tab count ({max_tabs}) reached"),
            };
        }
        let tab_id = self.allocate_tab_id().await;
        let url = normalize_target(&url);
        let selection = backend.map_or(self.config.browser.backend, backend_selection);
        let engine = TabEngine::select(&self.config.browser, selection, &url);
        if let (Some(from), TabEngine::Native) = (from, engine)
            && let Ok(native) = self.native_browser().await
        {
            native.open_from(from, &tab_id);
        }
        let fallback = self.may_fall_back(selection, engine, &url);
        let closed = self.begin_loading(&tab_id, &url, engine, fallback).await;
        let opened = tokio::select! {
            opened = self.open_with_fallback(
                engine,
                fallback,
                tab_id.clone(),
                &url,
                viewport.map(ViewportHint::semantic_viewport),
            ) => Some(opened),
            () = closed.wait() => None,
        };
        if let Some(request_id) = request_id.as_ref()
            && self.take_canceled_request(request_id).await
        {
            self.close_loading(&tab_id).await;
            self.close_engine_tabs(std::slice::from_ref(&tab_id)).await;
            self.consoles.forget(&tab_id);
            return Response::Error {
                message: format!("request {request_id} canceled"),
            };
        }
        let shown = match opened {
            Some(Ok((page, engine))) => self.finish_loading(&tab_id, page, engine, fallback).await,
            // (The daemon stops: the tab stays among the loading ones, for the session.)
            Some(Err(error)) => {
                return Response::Error {
                    message: error.to_string(),
                };
            }
            None => false,
        };
        if !shown {
            self.close_engine_tabs(std::slice::from_ref(&tab_id)).await;
            self.consoles.forget(&tab_id);
            return Response::Error {
                message: format!("tab {} was closed while it loaded", tab_id.as_str()),
            };
        }
        self.sleep_excess_tabs().await;
        let _ = self.save_session_to_disk().await;
        Response::Opened { tab_id }
    }

    /// Whether a tab `selection` put on `engine` may move to CDP when the
    /// native engine fails: only automatic choices, never local files.
    fn may_fall_back(&self, selection: BackendSelection, engine: TabEngine, url: &str) -> bool {
        selection == BackendSelection::Auto
            && engine == TabEngine::Native
            && self.config.browser.native_fallback
            && !is_local_target(url)
    }

    /// Open `url` in a new tab on `engine`; with `fallback`, a native failure
    /// (an error, a timeout, or a page that has no content and does not render
    /// any soon) reopens it on CDP. Returns the page and the engine that shows
    /// it.
    ///
    /// # Errors
    ///
    /// * Only [`TabError::Interrupted`].
    async fn open_with_fallback(
        &self,
        engine: TabEngine,
        fallback: bool,
        tab_id: TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<(SemanticPage, TabEngine)> {
        let budget = if fallback {
            NATIVE_FALLBACK_TIMEOUT
        } else {
            OPEN_TIMEOUT
        };
        let first = tokio::time::timeout(budget, async {
            let page = self
                .open_engine_tab(engine, tab_id.clone(), url, viewport)
                .await?;
            if fallback {
                self.unless_empty_at_first(&tab_id, page, viewport).await
            } else {
                Ok(page)
            }
        })
        .await;
        let native = match first {
            Ok(Ok(page)) if !(fallback && page_is_empty(&page)) => return Ok((page, engine)),
            Ok(Ok(page)) => Ok(page),
            Ok(Err(error @ TabError::Interrupted(_))) => return Err(error),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("timed out while loading/extracting page".to_string()),
        };
        match native {
            Err(failure) if !fallback => Ok((error_page(url, &failure), engine)),
            native => Ok(self
                .fall_back(&tab_id, url, viewport, native, Attempt::Automatic)
                .await),
        }
    }

    /// Opens `url`, which the native engine could not show, in Chromium. `native` is the empty
    /// page it made of it, or why it has none. Returns the page to show and the engine it is
    /// on: the native page with a notice when Chromium cannot show the page either, or an
    /// error page when there is none.
    ///
    /// Both engines hold the page until Chromium has it: one document more for a moment.
    async fn fall_back(
        &self,
        tab_id: &TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
        native: Result<SemanticPage, String>,
        attempt: Attempt,
    ) -> (SemanticPage, TabEngine) {
        if native.is_err() {
            self.close_native_document(tab_id).await;
        }
        let opening = self.open_browser_tab(tab_id.clone(), url, viewport, attempt);
        let reason = match tokio::time::timeout(OPEN_TIMEOUT, opening).await {
            Ok(Ok(page)) => {
                if native.is_ok() {
                    self.close_native_document(tab_id).await;
                }
                return (page, TabEngine::Cdp);
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => "timed out".to_string(),
        };
        match native {
            Ok(mut page) => {
                // (Not there any more, unless the time was up.)
                if let Some(browser) = self.browser.lock().await.as_mut() {
                    let _ = browser.close_tab(tab_id).await;
                }
                page.notice = Some(PageNotice {
                    title: "This page looks empty here".to_string(),
                    detail: format!("Chromium could not open it: {reason}"),
                    retry: true,
                });
                (sanitize_page(&page), TabEngine::Native)
            }
            Err(failure) => (
                error_page(url, &format!("native: {failure}; Chromium: {reason}")),
                TabEngine::Cdp,
            ),
        }
    }

    async fn close_native_document(&self, tab_id: &TabId) {
        let native = self.native.lock().await.clone();
        if let Some(native) = native {
            native.close_tab(tab_id);
        }
        let mut state = self.state.lock().await;
        state.visual.remove(tab_id);
        state.news.forget(tab_id);
        // (What its page asked for goes with it.)
        state.visual_pending.remove(tab_id);
        state.auto_tabs.remove(tab_id);
    }

    async fn open_engine_tab(
        &self,
        engine: TabEngine,
        tab_id: TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match engine {
            TabEngine::Cdp => Ok(self
                .open_browser_tab(tab_id, url, viewport, Attempt::Asked)
                .await?),
            TabEngine::Native => {
                self.native_load(&tab_id, url, HistoryMode::Push, viewport)
                    .await
            }
        }
    }

    async fn open_tab_count(&self) -> usize {
        let state = self.state.lock().await;
        let count = state.tabs.len() + state.loading.len();
        drop(state);
        count
    }

    async fn handle_cancel(&self, request_id: String) -> Response {
        let mut state = self.state.lock().await;
        state.canceled_requests.insert(request_id);
        drop(state);
        Response::Ok
    }

    async fn is_request_canceled(&self, request_id: &str) -> bool {
        let state = self.state.lock().await;
        let canceled = state.canceled_requests.contains(request_id);
        drop(state);
        canceled
    }

    async fn take_canceled_request(&self, request_id: &str) -> bool {
        let mut state = self.state.lock().await;
        let canceled = state.canceled_requests.remove(request_id);
        drop(state);
        canceled
    }

    async fn allocate_tab_id(&self) -> TabId {
        let mut state = self.state.lock().await;
        let tab_id = TabId::new(format!("tab-{}", state.next_tab_id));
        state.next_tab_id += 1;
        drop(state);
        tab_id
    }

    async fn handle_follow_link(&self, link_id: u32, viewport: Option<ViewportHint>) -> Response {
        let mut target = self.follow_link_target(link_id).await;
        if target.is_none() {
            let _ = self.handle_active_snapshot(viewport).await;
            target = self.follow_link_target(link_id).await;
        }
        let Some((tab_id, action_id, url)) = target else {
            return Response::Error {
                message: format!("unknown link id {link_id}"),
            };
        };

        if let Some(action_id) = action_id {
            return self.handle_activate_action(action_id, viewport).await;
        }

        self.navigate_and_store(tab_id, &url, viewport).await
    }

    async fn follow_link_target(&self, link_id: u32) -> Option<(TabId, Option<ActionId>, String)> {
        let state = self.state.lock().await;
        let tab_id = state.active_tab.clone()?;
        let page = state.tabs.get(&tab_id)?.cached_page.clone()?;
        drop(state);
        let target = page.links().into_iter().find(|link| link.id == link_id)?;
        Some((tab_id, target.action_id, target.url))
    }

    async fn control_action_id(&self, control_id: u32) -> Option<ActionId> {
        let state = self.state.lock().await;
        let tab_id = state.active_tab.clone()?;
        let page = state.tabs.get(&tab_id)?.cached_page.clone()?;
        drop(state);
        page.controls()
            .into_iter()
            .find(|control| control.id == control_id)?
            .action_id
    }

    async fn handle_switch_tab(&self, tab_id: TabId) -> Response {
        let mut state = self.state.lock().await;
        let seq = state.next_activity_seq();
        let Some(tab) = state.tabs.get_mut(&tab_id) else {
            let message = if state.loading.contains_key(&tab_id) {
                format!("tab {} is still loading", tab_id.as_str())
            } else {
                format!("unknown tab {}", tab_id.as_str())
            };
            return Response::Error { message };
        };
        tab.last_active_seq = seq;
        state.active_tab = Some(tab_id.clone());
        drop(state);
        self.sleep_excess_tabs().await;
        let _ = self.save_session_to_disk().await;
        Response::Opened { tab_id }
    }

    async fn handle_save_session(&self) -> Response {
        self.save_session_to_disk().await.map_or_else(
            |error| Response::Error {
                message: error.to_string(),
            },
            |()| Response::Ok,
        )
    }

    async fn handle_restore_session(&self) -> Response {
        match self.restore_session_from_disk().await {
            Ok(Some(tab_id)) => Response::Opened { tab_id },
            Ok(None) => Response::Ok,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_clear_session(&self) -> Response {
        self.session_file.set_ours(false);
        let path = self.paths.session_file();
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Response::Ok,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Response::Ok,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_close_tab(&self, tab_id: TabId) -> Response {
        if self.close_loading(&tab_id).await {
            let _ = self.save_session_to_disk().await;
            return self
                .active_tab_id()
                .await
                .map_or(Response::Ok, |tab_id| Response::Opened { tab_id });
        }
        self.closing.announce(&tab_id);
        self.forget_windows(&tab_id).await;
        self.close_engine_tabs(std::slice::from_ref(&tab_id)).await;

        let mut state = self.state.lock().await;
        self.consoles.forget(&tab_id);
        if state.tabs.remove(&tab_id).is_none() {
            return Response::Error {
                message: format!("unknown tab {}", tab_id.as_str()),
            };
        }
        if state.active_tab.as_ref() == Some(&tab_id) {
            state.active_tab = state.tabs.keys().next().cloned();
        }
        let active_tab = state.active_tab.clone();
        drop(state);
        let _ = self.save_session_to_disk().await;
        active_tab.map_or(Response::Ok, |tab_id| Response::Opened { tab_id })
    }

    async fn handle_next_tab(&self) -> Response {
        self.switch_relative_tab(1).await
    }

    async fn handle_previous_tab(&self) -> Response {
        self.switch_relative_tab(-1).await
    }

    async fn switch_relative_tab(&self, offset: isize) -> Response {
        let mut state = self.state.lock().await;
        let tabs = state.tabs.keys().cloned().collect::<Vec<_>>();
        if tabs.is_empty() {
            return Response::Error {
                message: "no tabs".to_string(),
            };
        }
        let current_index = state
            .active_tab
            .as_ref()
            .and_then(|active| tabs.iter().position(|tab| tab == active))
            .unwrap_or(0);
        let target_index = if offset.is_negative() {
            current_index
                .checked_sub(offset.unsigned_abs())
                .unwrap_or(tabs.len() - 1)
        } else {
            (current_index + usize::try_from(offset).unwrap_or(0)) % tabs.len()
        };
        let tab_id = tabs[target_index].clone();
        let seq = state.next_activity_seq();
        if let Some(tab) = state.tabs.get_mut(&tab_id) {
            tab.last_active_seq = seq;
        }
        state.active_tab = Some(tab_id.clone());
        drop(state);
        self.sleep_excess_tabs().await;
        let _ = self.save_session_to_disk().await;
        Response::Opened { tab_id }
    }

    async fn handle_active_snapshot(&self, viewport: Option<ViewportHint>) -> Response {
        let state = self.state.lock().await;
        let Some(tab_id) = state.active_tab.clone() else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        let Some(tab) = state.tabs.get(&tab_id) else {
            return Response::Error {
                message: format!("unknown active tab {}", tab_id.as_str()),
            };
        };
        let semantic_viewport = viewport.map(ViewportHint::semantic_viewport);
        let cached_page = tab.cached_page.clone();
        let needs_refresh = tab.needs_refresh(semantic_viewport);
        let url = tab.url.clone();
        drop(state);
        if needs_refresh {
            let page = self
                .refresh_tab_page(tab_id.clone(), &url, semantic_viewport)
                .await;
            return Response::ActiveSnapshot { tab_id, page };
        }
        let Some(page) = cached_page else {
            unreachable!("refresh required when active cached page is missing")
        };
        Response::ActiveSnapshot { tab_id, page }
    }

    async fn handle_reload(&self, viewport: Option<ViewportHint>) -> Response {
        let Some((tab_id, url)) = self.active_tab_url().await else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        let page = self
            .reload_as_asked(&tab_id, &url, viewport.map(ViewportHint::semantic_viewport))
            .await;
        self.store_loaded(tab_id, &url, page).await
    }

    async fn handle_back(&self, viewport: Option<ViewportHint>) -> Response {
        let Some(tab_id) = self.active_tab_id().await else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        match self
            .back_page(&tab_id, viewport.map(ViewportHint::semantic_viewport))
            .await
        {
            Ok(page) => self.store_page(tab_id, page).await,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_forward(&self, viewport: Option<ViewportHint>) -> Response {
        let Some(tab_id) = self.active_tab_id().await else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        match self
            .forward_page(&tab_id, viewport.map(ViewportHint::semantic_viewport))
            .await
        {
            Ok(page) => self.store_page(tab_id, page).await,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_scroll_to(&self, y_px: u32, viewport: Option<ViewportHint>) -> Response {
        let Some(tab_id) = self.active_tab_id().await else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        match self
            .scroll_page(&tab_id, y_px, viewport.map(ViewportHint::semantic_viewport))
            .await
        {
            Ok(page) => self.store_page(tab_id, page).await,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_activate_action(
        &self,
        action_id: ActionId,
        viewport: Option<ViewportHint>,
    ) -> Response {
        let Some(tab_id) = self.active_tab_id().await else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        match self
            .activate_action(
                &tab_id,
                &action_id,
                viewport.map(ViewportHint::semantic_viewport),
            )
            .await
        {
            Ok(page) => self.store_page(tab_id, page).await,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_input_text_action(
        &self,
        action_id: ActionId,
        text: String,
        viewport: Option<ViewportHint>,
    ) -> Response {
        let Some(tab_id) = self.active_tab_id().await else {
            return Response::Error {
                message: "no active tab".to_string(),
            };
        };
        match self
            .input_text_action(
                &tab_id,
                &action_id,
                &text,
                viewport.map(ViewportHint::semantic_viewport),
            )
            .await
        {
            Ok(page) => self.store_page(tab_id, page).await,
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    async fn handle_click_control(&self, control_id: u32) -> Response {
        let Some(action_id) = self.control_action_id_after_wake(control_id).await else {
            return Response::Error {
                message: format!("unknown control id {control_id}"),
            };
        };
        self.handle_activate_action(action_id, None).await
    }

    async fn handle_input_text(&self, control_id: u32, text: String) -> Response {
        let Some(action_id) = self.control_action_id_after_wake(control_id).await else {
            return Response::Error {
                message: format!("unknown control id {control_id}"),
            };
        };
        self.handle_input_text_action(action_id, text, None).await
    }

    async fn control_action_id_after_wake(&self, control_id: u32) -> Option<ActionId> {
        let mut action_id = self.control_action_id(control_id).await;
        if action_id.is_none() {
            let _ = self.handle_active_snapshot(None).await;
            action_id = self.control_action_id(control_id).await;
        }
        action_id
    }

    async fn active_tab_id(&self) -> Option<TabId> {
        let state = self.state.lock().await;
        let tab_id = state.active_tab.clone();
        drop(state);
        tab_id
    }

    async fn active_tab_url(&self) -> Option<(TabId, String)> {
        let state = self.state.lock().await;
        let tab_id = state.active_tab.clone()?;
        let url = state.tabs.get(&tab_id)?.url.clone();
        drop(state);
        Some((tab_id, url))
    }

    async fn refresh_tab_page(
        &self,
        tab_id: TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> SemanticPage {
        // A native tab still holding its document is extracted again, keeping
        // its state (form input, scripts, visual-mode edits); anything else
        // reloads.
        let page = match self.native_reextract(&tab_id, viewport).await {
            Some(page) => page,
            None => self
                .reload_page(&tab_id, url, viewport)
                .await
                .unwrap_or_else(|error| error_page(url, &error.to_string())),
        };
        self.store_page_state(tab_id.clone(), page.clone()).await;
        self.sleep_excess_tabs().await;
        let _ = self.save_session_to_disk().await;
        // (As it is stored: with the notice it had.)
        let stored = self
            .state
            .lock()
            .await
            .tabs
            .get(&tab_id)
            .and_then(|tab| tab.cached_page.clone());
        stored.unwrap_or(page)
    }

    /// Extract a native tab's live document again, when it has one.
    async fn native_reextract(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Option<SemanticPage> {
        if self.tab_engine(tab_id).await != TabEngine::Native {
            return None;
        }
        let native = self.native.lock().await.clone()?;
        if !native.has_tab(tab_id) {
            return None;
        }
        let tab = tab_id.clone();
        run_blocking(move || native.extract(&tab, viewport))
            .await
            .ok()
    }

    async fn store_page(&self, tab_id: TabId, page: SemanticPage) -> Response {
        self.store_page_state(tab_id.clone(), page).await;
        self.sleep_excess_tabs().await;
        let _ = self.save_session_to_disk().await;
        Response::Opened { tab_id }
    }

    async fn store_page_state(&self, tab_id: TabId, page: SemanticPage) {
        self.store_page_state_with(tab_id, page, None).await;
    }

    /// Store a tab's page; `engine` sets the backend of a new tab (CDP when
    /// `None`) or switches an existing one.
    async fn store_page_state_with(
        &self,
        tab_id: TabId,
        page: SemanticPage,
        engine: Option<TabEngine>,
    ) {
        self.state.lock().await.show_page(tab_id, page, engine);
    }

    async fn handle_snapshot(&self, tab_id: &TabId, viewport: Option<ViewportHint>) -> Response {
        let state = self.state.lock().await;
        let Some(tab) = state.tabs.get(tab_id) else {
            return Response::Error {
                message: format!("unknown tab {}", tab_id.as_str()),
            };
        };
        let semantic_viewport = viewport.map(ViewportHint::semantic_viewport);
        let cached_page = tab.cached_page.clone();
        let needs_refresh = tab.needs_refresh(semantic_viewport);
        let url = tab.url.clone();
        drop(state);
        if needs_refresh {
            let page = self
                .refresh_tab_page(tab_id.clone(), &url, semantic_viewport)
                .await;
            return Response::Snapshot { page };
        }
        let Some(page) = cached_page else {
            unreachable!("refresh required when cached page is missing")
        };
        Response::Snapshot { page }
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn open_browser_tab(
        &self,
        tab_id: TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
        attempt: Attempt,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        let mut browser = self.browser.lock().await;
        if attempt == Attempt::Automatic
            && let Some(browser) = browser.as_mut()
            && let Some(stuck) = browser.stuck()
            && browser.is_running()?
        {
            return Err(stuck);
        }
        self.ensure_browser_running(&mut browser).await?;
        let Some(browser) = browser.as_mut() else {
            unreachable!("browser initialized above")
        };
        browser.open_tab(tab_id, url, viewport).await
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn navigate_browser_tab(
        &self,
        tab_id: &TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        let mut browser = self.browser.lock().await;
        self.ensure_browser_running(&mut browser).await?;
        let Some(browser) = browser.as_mut() else {
            unreachable!("browser initialized above")
        };
        browser.navigate_tab(tab_id, url, viewport).await
    }

    /// Launches Chromium if it does not run, and anew if it held its last request back: it may
    /// have what it waited for now, and has no page from the network to lose.
    async fn ensure_browser_running(
        &self,
        browser: &mut Option<CdpBrowser>,
    ) -> Result<(), trowser_browser_cdp::CdpError> {
        if let Some(stuck) = browser.as_mut().filter(|browser| browser.stuck().is_some()) {
            let _ = stuck.shutdown().await;
        }
        let needs_launch = match browser.as_mut() {
            Some(browser) => !browser.is_running()?,
            None => true,
        };
        if needs_launch {
            *browser = None;
            let config = self.cdp_config();
            let launch = move || async move { CdpBrowser::launch(&config).await };
            *browser = Some(self.lifecycle.launch(launch).await?);
        }
        Ok(())
    }

    async fn ensure_browser_tab_awake(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<(), trowser_browser_cdp::CdpError> {
        let browser_needs_restart = {
            let mut browser = self.browser.lock().await;
            match browser.as_mut() {
                Some(running_browser) => {
                    let running = running_browser.is_running()?;
                    if !running {
                        *browser = None;
                    }
                    !running
                }
                None => true,
            }
        };
        let state = self.state.lock().await;
        let Some(tab) = state.tabs.get(tab_id) else {
            return Err(trowser_browser_cdp::CdpError::PageAction(format!(
                "unknown tab {}",
                tab_id.as_str()
            )));
        };
        let needs_wake =
            browser_needs_restart || tab.lifecycle.is_sleeping() || tab.cached_page.is_none();
        let url = tab.url.clone();
        drop(state);

        if needs_wake {
            let page = self.cdp_reload_page(tab_id, &url, viewport).await?;
            self.store_page_state(tab_id.clone(), page).await;
        }
        Ok(())
    }

    async fn sleep_excess_tabs(&self) {
        let Some(max_awake_tabs) = self.config.resources.max_awake_tabs else {
            return;
        };

        let tabs_to_sleep = {
            let state = self.state.lock().await;
            let awake_count = state
                .tabs
                .values()
                .filter(|tab| tab.lifecycle == TabLifecycle::Awake)
                .count();
            let sleep_count = awake_count.saturating_sub(max_awake_tabs);
            if sleep_count == 0 {
                return;
            }

            let mut candidates = state
                .tabs
                .iter()
                .filter(|(tab_id, tab)| {
                    state.active_tab.as_ref() != Some(*tab_id)
                        && tab.lifecycle == TabLifecycle::Awake
                })
                .map(|(tab_id, tab)| (tab.last_active_seq, tab_id.clone()))
                .collect::<Vec<_>>();
            drop(state);
            candidates.sort_by_key(|(last_active_seq, tab_id)| (*last_active_seq, tab_id.clone()));
            candidates
                .into_iter()
                .take(sleep_count)
                .map(|(_, tab_id)| tab_id)
                .collect::<Vec<_>>()
        };

        if tabs_to_sleep.is_empty() {
            return;
        }

        self.end_engine_tabs(&tabs_to_sleep, NativeBrowser::sleep_tab)
            .await;

        let mut state = self.state.lock().await;
        let active_tab = state.active_tab.clone();
        for tab_id in tabs_to_sleep {
            if active_tab.as_ref() != Some(&tab_id)
                && let Some(tab) = state.tabs.get_mut(&tab_id)
            {
                tab.lifecycle = TabLifecycle::Sleeping;
            }
        }
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn cdp_reload_page(
        &self,
        tab_id: &TabId,
        fallback_url: &str,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        let mut browser = self.browser.lock().await;
        self.ensure_browser_running(&mut browser).await?;
        let Some(browser) = browser.as_mut() else {
            unreachable!("browser initialized above")
        };
        match browser.reload_tab(tab_id, viewport).await {
            Ok(page) => Ok(page),
            Err(_) => {
                browser
                    .open_tab(tab_id.clone(), fallback_url, viewport)
                    .await
            }
        }
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn cdp_back_page(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        self.ensure_browser_tab_awake(tab_id, viewport).await?;
        let mut browser = self.browser.lock().await;
        let Some(browser) = browser.as_mut() else {
            return Err(trowser_browser_cdp::CdpError::NavigationHistory);
        };
        browser.back_tab(tab_id, viewport).await
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn cdp_forward_page(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        self.ensure_browser_tab_awake(tab_id, viewport).await?;
        let mut browser = self.browser.lock().await;
        let Some(browser) = browser.as_mut() else {
            return Err(trowser_browser_cdp::CdpError::NavigationHistory);
        };
        browser.forward_tab(tab_id, viewport).await
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn cdp_scroll_page(
        &self,
        tab_id: &TabId,
        y_px: u32,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        self.ensure_browser_tab_awake(tab_id, viewport).await?;
        let mut browser = self.browser.lock().await;
        let Some(browser) = browser.as_mut() else {
            return Err(trowser_browser_cdp::CdpError::PageAction(
                "browser is not connected".to_string(),
            ));
        };
        browser.scroll_tab(tab_id, y_px, viewport).await
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn cdp_activate_action(
        &self,
        tab_id: &TabId,
        action_id: &ActionId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        self.ensure_browser_tab_awake(tab_id, viewport).await?;
        let mut browser = self.browser.lock().await;
        let Some(browser) = browser.as_mut() else {
            return Err(trowser_browser_cdp::CdpError::PageAction(
                "browser is not connected".to_string(),
            ));
        };
        browser.activate_action(tab_id, action_id, viewport).await
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "browser mutex intentionally serializes access to persistent CDP page targets"
    )]
    async fn cdp_input_text_action(
        &self,
        tab_id: &TabId,
        action_id: &ActionId,
        text: &str,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, trowser_browser_cdp::CdpError> {
        self.ensure_browser_tab_awake(tab_id, viewport).await?;
        let mut browser = self.browser.lock().await;
        let Some(browser) = browser.as_mut() else {
            return Err(trowser_browser_cdp::CdpError::PageAction(
                "browser is not connected".to_string(),
            ));
        };
        browser
            .input_text_action(tab_id, action_id, text, viewport)
            .await
    }

    async fn set_tab_engine(&self, tab_id: &TabId, engine: TabEngine) {
        let mut state = self.state.lock().await;
        if let Some(tab) = state.tabs.get_mut(tab_id) {
            tab.engine = engine;
        }
    }

    async fn tab_engine(&self, tab_id: &TabId) -> TabEngine {
        let state = self.state.lock().await;
        let engine = state
            .tabs
            .get(tab_id)
            .map_or(TabEngine::Cdp, |tab| tab.engine);
        drop(state);
        engine
    }

    async fn navigate_tab(
        &self,
        tab_id: &TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self.navigate_browser_tab(tab_id, url, viewport).await?),
            TabEngine::Native => {
                self.load_or_fall_back(tab_id, url, HistoryMode::Push, viewport, Attempt::Automatic)
                    .await
            }
        }
    }

    /// Loads `url` in the native `tab_id`. An automatically chosen tab moves to CDP when the
    /// native engine cannot show the page and Chromium can.
    async fn load_or_fall_back(
        &self,
        tab_id: &TabId,
        url: &str,
        history: HistoryMode,
        viewport: Option<SemanticViewport>,
        attempt: Attempt,
    ) -> TabResult<SemanticPage> {
        let fallback = !is_local_target(url) && self.state.lock().await.auto_tabs.contains(tab_id);
        let page = self.native_load(tab_id, url, history, viewport).await;
        if !fallback {
            return page;
        }
        let page = match page {
            Ok(page) => self.unless_empty_at_first(tab_id, page, viewport).await,
            Err(error) => Err(error),
        };
        let native = match page {
            Ok(page) if !page_is_empty(&page) => return Ok(page),
            Ok(page) => Ok(page),
            Err(error @ TabError::Interrupted(_)) => return Err(error),
            Err(error) => Err(error.to_string()),
        };
        let (page, engine) = self.fall_back(tab_id, url, viewport, native, attempt).await;
        if !self.state.lock().await.tabs.contains_key(tab_id) {
            self.close_engine_tabs(std::slice::from_ref(tab_id)).await;
            self.consoles.forget(tab_id);
            return Err(TabError::Interrupted(format!(
                "tab {} was closed while it loaded",
                tab_id.as_str()
            )));
        }
        self.set_tab_engine(tab_id, engine).await;
        Ok(page)
    }

    /// Loads the page of `tab_id` again because the user asked for it: what failed before is
    /// tried again.
    async fn reload_as_asked(
        &self,
        tab_id: &TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        if !self.state.lock().await.auto_tabs.contains(tab_id) {
            return self.reload_page(tab_id, url, viewport).await;
        }
        let native = self.native_browser().await?;
        let (url, history) = native.current_url(tab_id).map_or_else(
            || (url.to_string(), HistoryMode::Push),
            |url| (url, HistoryMode::Replace),
        );
        let row = native.scroll_row(tab_id);
        let page = self
            .load_or_fall_back(tab_id, &url, history, viewport, Attempt::Asked)
            .await?;
        self.show_at(tab_id, native.restored_row(tab_id, row)).await;
        Ok(page)
    }

    async fn reload_page(
        &self,
        tab_id: &TabId,
        fallback_url: &str,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self.cdp_reload_page(tab_id, fallback_url, viewport).await?),
            TabEngine::Native => {
                let native = self.native_browser().await?;
                let (url, history) = native.current_url(tab_id).map_or_else(
                    || (fallback_url.to_string(), HistoryMode::Push),
                    |url| (url, HistoryMode::Replace),
                );
                let row = native.scroll_row(tab_id);
                let page = self.native_load(tab_id, &url, history, viewport).await?;
                self.show_at(tab_id, native.restored_row(tab_id, row)).await;
                Ok(page)
            }
        }
    }

    async fn back_page(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self.cdp_back_page(tab_id, viewport).await?),
            TabEngine::Native => self.native_traverse(tab_id, -1, viewport).await,
        }
    }

    async fn forward_page(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self.cdp_forward_page(tab_id, viewport).await?),
            TabEngine::Native => self.native_traverse(tab_id, 1, viewport).await,
        }
    }

    async fn scroll_page(
        &self,
        tab_id: &TabId,
        y_px: u32,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self.cdp_scroll_page(tab_id, y_px, viewport).await?),
            TabEngine::Native => {
                // The native document has no scroll state of its own yet: the
                // page is re-extracted and reports the client's offset.
                let native = self.native_awake(tab_id, viewport).await?;
                let tab = tab_id.clone();
                let mut page = run_blocking(move || native.extract(&tab, viewport)).await?;
                page.scroll_y_px = y_px;
                Ok(page)
            }
        }
    }

    async fn activate_action(
        &self,
        tab_id: &TabId,
        action_id: &ActionId,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self
                .cdp_activate_action(tab_id, action_id, viewport)
                .await?),
            TabEngine::Native => {
                let native = self.native_awake(tab_id, viewport).await?;
                let (tab, action) = (tab_id.clone(), action_id.clone());
                let activation = {
                    let native = Arc::clone(&native);
                    run_blocking(move || native.activate(&tab, &action)).await?
                };
                match activation {
                    Activation::Navigate(url) => {
                        self.native_load(tab_id, &url, HistoryMode::Push, viewport)
                            .await
                    }
                    Activation::Changed => {
                        let tab = tab_id.clone();
                        run_blocking(move || native.extract(&tab, viewport)).await
                    }
                }
            }
        }
    }

    async fn input_text_action(
        &self,
        tab_id: &TabId,
        action_id: &ActionId,
        text: &str,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        match self.tab_engine(tab_id).await {
            TabEngine::Cdp => Ok(self
                .cdp_input_text_action(tab_id, action_id, text, viewport)
                .await?),
            TabEngine::Native => {
                let native = self.native_awake(tab_id, viewport).await?;
                let (tab, action, text) = (tab_id.clone(), action_id.clone(), text.to_string());
                run_blocking(move || {
                    native.input_text(&tab, &action, &text)?;
                    native.extract(&tab, viewport)
                })
                .await
            }
        }
    }

    /// Close tabs on whichever backend holds them.
    async fn close_engine_tabs(&self, tab_ids: &[TabId]) {
        self.end_engine_tabs(tab_ids, NativeBrowser::close_tab)
            .await;
    }

    /// Ends the pages of tabs on whichever backend holds them; native ones with `end`.
    async fn end_engine_tabs(&self, tab_ids: &[TabId], end: fn(&NativeBrowser, &TabId) -> bool) {
        {
            let mut browser = self.browser.lock().await;
            if let Some(browser) = browser.as_mut() {
                for tab_id in tab_ids {
                    let _ = browser.close_tab(tab_id).await;
                }
            }
        }
        let native = self.native.lock().await.clone();
        if let Some(native) = native {
            for tab_id in tab_ids {
                end(&native, tab_id);
            }
        }
        let mut state = self.state.lock().await;
        for tab_id in tab_ids {
            state.visual.remove(tab_id);
            state.news.forget(tab_id);
            state.show_at.remove(tab_id);
        }
    }

    /// The native backend, created on first use.
    async fn native_browser(&self) -> TabResult<Arc<NativeBrowser>> {
        let mut native = self.native.lock().await;
        if let Some(native) = native.as_ref() {
            return Ok(Arc::clone(native));
        }
        let created = Arc::new(create_native(&self.native_config())?);
        *native = Some(Arc::clone(&created));
        drop(native);
        Ok(created)
    }

    /// The native backend, with `tab_id`'s document loaded (a sleeping tab is
    /// loaded again from its URL).
    async fn native_awake(
        &self,
        tab_id: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<Arc<NativeBrowser>> {
        let native = self.native_browser().await?;
        if !native.has_tab(tab_id) {
            let url = {
                let state = self.state.lock().await;
                let url = state.tabs.get(tab_id).map(|tab| tab.url.clone());
                drop(state);
                url.ok_or_else(|| TabError::Other(format!("unknown tab {}", tab_id.as_str())))?
            };
            let history = native
                .current_url(tab_id)
                .map_or(HistoryMode::Push, |_| HistoryMode::Replace);
            let page = self.native_load(tab_id, &url, history, viewport).await?;
            self.store_page_state(tab_id.clone(), page).await;
        }
        Ok(native)
    }

    /// Fetch `url` (async, on the daemon runtime), then host and extract it
    /// on a blocking thread.
    async fn native_load(
        &self,
        tab_id: &TabId,
        url: &str,
        history: HistoryMode,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        let is_viewed = {
            let mut state = self.state.lock().await;
            state.show_at.remove(tab_id);
            state.is_viewed
        };
        // (Taken before the fetch: a tab that is closed is not among the loading ones any more.)
        let closed = self.loading_closed(tab_id).await;
        let native = self.native_browser().await?;
        native.set_viewed(tab_id, is_viewed);
        let (document, early) = native.fetch_for(tab_id, url).await?;
        let (tab, engine) = (tab_id.clone(), Arc::clone(&native));
        let page = run_blocking(move || {
            let native = engine;
            let page = native.commit_begun(&tab, &document, early, history, viewport);
            // (Closed before the document was there to close.)
            if closed.is_some_and(|closed| closed.is_closed()) {
                native.close_tab(&tab);
            }
            page
        })
        .await?;
        self.relink_opened(tab_id).await;
        self.finish_page(tab_id, native).await;
        Ok(page)
    }

    /// Goes `delta` entries in the history of `tab_id`: in its page, or to one that is kept, else
    /// it loads what was there.
    pub(crate) async fn native_traverse(
        &self,
        tab_id: &TabId,
        delta: isize,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        let native = self.native_browser().await?;
        let (engine, tab) = (Arc::clone(&native), tab_id.clone());
        let there = run_blocking(move || engine.traverse(&tab, delta, viewport)).await?;
        if let Some(page) = there {
            self.show_at(tab_id, native.scroll_row(tab_id)).await;
            self.finish_page(tab_id, native).await;
            return Ok(page);
        }
        let (index, url) = native
            .history_entry(tab_id, delta)
            .ok_or(TabError::Cdp(CdpError::NavigationHistory))?;
        let row = native.entry_scroll_row(tab_id, delta);
        let page = self
            .native_load(tab_id, &url, HistoryMode::Traverse(index), viewport)
            .await?;
        self.show_at(tab_id, native.restored_row(tab_id, row)).await;
        Ok(page)
    }

    /// The view of the active tab's page starts at `row`.
    async fn note_scroll(&self, row: u32) {
        let native = self.native.lock().await.clone();
        if let (Some(native), Some(tab)) = (native, self.active_tab_id().await)
            && !self.state.lock().await.show_at.contains_key(&tab)
        {
            native.scrolled_to(&tab, row);
        }
    }

    /// Has the next frame of `tab`, which shows another page now, start at `row`.
    async fn show_at(&self, tab: &TabId, row: u32) {
        self.state.lock().await.show_at.insert(tab.clone(), row);
    }

    fn native_config(&self) -> NativeBackendConfig {
        const MIB: u64 = 1024 * 1024;
        let (ticker, arrivals) = (Arc::clone(&self.ticker), self.arrivals.clone());
        let network = &self.config.network;
        let resources = &self.config.resources;
        let defaults = FetchLimits::default();
        NativeBackendConfig {
            limits: FetchLimits {
                max_redirects: network.max_redirects,
                timeout: Duration::from_secs(network.timeout_secs.max(1)),
                script_request_timeout: Duration::from_secs(
                    network.script_request_timeout_secs.max(1),
                ),
                connect_timeout: Duration::from_secs(network.connect_timeout_secs.max(1)),
                max_bytes: network.max_response_bytes,
                user_agent: network.user_agent.clone().unwrap_or(defaults.user_agent),
                http3: network.http3,
            },
            isolation: match self.config.browser.isolation {
                IsolationConfig::Thread => IsolationMode::Thread,
                IsolationConfig::Process => IsolationMode::Process,
            },
            page_memory_bytes: resources.page_memory_mb.saturating_mul(MIB),
            kept_pages: resources.kept_pages,
            http_cache_bytes: resources.http_cache_mb.saturating_mul(MIB),
            // (Who wants no downloads in files does not want to read there what was visited.)
            http3_file: match self.config.browser.profile.as_str() {
                "temporary" | "private" => None,
                _ if resources.http_disk_cache_mb == 0 => None,
                profile => Some(self.paths.http3_file(profile)),
            },
            local_storage_dir: match self.config.browser.profile.as_str() {
                "temporary" | "private" => None,
                profile => Some(self.paths.local_storage_dir(profile)),
            },
            http_cache_files: match self.config.browser.profile.as_str() {
                "temporary" | "private" => None,
                profile => Some(HttpCacheFiles {
                    directory: self.paths.http_cache_dir(profile),
                    bytes: resources.http_disk_cache_mb.saturating_mul(MIB),
                }),
            },
            scripts: self.config.browser.native_scripts,
            script_limits: ScriptLimits {
                memory_bytes: resources.script_memory_mb.saturating_mul(MIB),
                turn: Duration::from_millis(resources.script_turn_ms.max(1)),
                code_cache_bytes: resources.script_code_cache_mb.saturating_mul(MIB),
            },
            subresources: SubresourcePolicy {
                local: true,
                network: true,
                block_images: self.config.resources.block_images,
                block_fonts: self.config.resources.block_fonts,
            },
            private_networks: network.block_private_networks.then(|| {
                Arc::new(PrivateNetworkRule {
                    sites: network.private_network_sites.clone(),
                    hint: PRIVATE_NETWORK_HINT.to_owned(),
                })
            }),
            cookies: Arc::clone(&self.cookies),
            wake: Some(NetworkWake::new(move || {
                arrivals.announce();
                ticker.wake();
            })),
            consoles: self.consoles.clone(),
        }
    }

    fn cdp_config(&self) -> CdpBackendConfig {
        CdpBackendConfig {
            browser_binary: self.config.browser.binary.clone(),
            headless: self.config.browser.headless,
            resource_policy: self.resource_policy(),
            profile_dir: self.profile_dir(),
            consoles: self.consoles.clone(),
        }
    }

    fn profile_dir(&self) -> Option<std::path::PathBuf> {
        match self.config.browser.profile.as_str() {
            "temporary" | "private" => None,
            profile => Some(self.paths.profiles_dir().join(profile)),
        }
    }

    const fn resource_policy(&self) -> CdpResourcePolicy {
        CdpResourcePolicy {
            block_images: self.config.resources.block_images,
            block_media: self.config.resources.block_video,
            block_fonts: self.config.resources.block_fonts,
            block_ads: self.config.resources.block_ads,
            block_trackers: self.config.resources.block_trackers,
        }
    }

    async fn shutdown_browser(&self) {
        let mut browser = self.browser.lock().await;
        if let Some(browser) = browser.as_mut() {
            let _ = browser.shutdown().await;
        }
        *browser = None;
    }

    async fn save_session_to_disk(&self) -> std::io::Result<()> {
        let save = self.session_file.begin();
        let mut snapshot = self.snapshot().await;
        snapshot.tabs.iter_mut().for_each(loading::forget_loading);
        let json = serde_json::to_vec_pretty(&snapshot).map_err(std::io::Error::other)?;
        self.session_file
            .write(save, self.paths.session_file(), json)
            .await
    }

    async fn restore_session_from_disk(&self) -> std::io::Result<Option<TabId>> {
        let path = self.paths.session_file();
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let snapshot =
            serde_json::from_slice::<SessionSnapshot>(&bytes).map_err(std::io::Error::other)?;
        self.shutdown_browser().await;
        {
            let mut state = self.state.lock().await;
            state.tabs.clear();
            self.consoles.forget_all();
            state.auto_tabs.clear();
            state.active_tab = None;
            state.next_tab_id = next_tab_id_after(&snapshot);
            state.activity_seq = 0;
        }

        {
            let mut state = self.state.lock().await;
            for tab in &snapshot.tabs {
                let seq = state.next_activity_seq();
                let (engine, fallback) =
                    TabEngine::restored(&self.config.browser, tab, NATIVE_ENGINE).unwrap_or_else(
                        || {
                            let selection = self.config.browser.backend;
                            let engine =
                                TabEngine::select(&self.config.browser, selection, &tab.url);
                            (engine, self.may_fall_back(selection, engine, &tab.url))
                        },
                    );
                if fallback {
                    state.auto_tabs.insert(tab.id.clone());
                }
                state.tabs.insert(
                    tab.id.clone(),
                    TabEntry::sleeping_from_summary(tab, seq, engine),
                );
            }
        }
        let active_tab = snapshot
            .active_tab
            .filter(|tab_id| snapshot.tabs.iter().any(|tab| &tab.id == tab_id))
            .or_else(|| snapshot.tabs.first().map(|tab| tab.id.clone()));
        let mut state = self.state.lock().await;
        if let Some(tab_id) = &active_tab {
            let seq = state.next_activity_seq();
            if let Some(tab) = state.tabs.get_mut(tab_id) {
                tab.last_active_seq = seq;
            }
        }
        state.active_tab.clone_from(&active_tab);
        drop(state);
        self.session_file.set_ours(true);
        Ok(active_tab)
    }

    async fn snapshot(&self) -> SessionSnapshot {
        let state = self.state.lock().await;
        let tabs = state
            .tabs
            .iter()
            .map(|(id, tab)| TabSummary {
                id: id.clone(),
                url: tab.url.clone(),
                title: tab.title.clone(),
                active: state.active_tab.as_ref() == Some(id),
                sleeping: tab.lifecycle.is_sleeping(),
                backend: Some(tab.engine.backend()),
                backend_fallback: state.auto_tabs.contains(id),
                history: None,
            })
            .collect::<Vec<_>>();
        let native_tabs = state
            .tabs
            .iter()
            .filter(|(_, tab)| tab.engine == TabEngine::Native)
            .map(|(id, _)| id.clone())
            .collect::<BTreeSet<_>>();
        let loading = state
            .loading
            .iter()
            .map(|(id, tab)| tab.summary(id))
            .collect::<Vec<_>>();
        let active_tab = state.active_tab.clone();
        drop(state);
        // Native tabs keep their history in the daemon; Chromium's is not
        // queried, so those tabs leave it unknown.
        let native = self.native.lock().await.clone();
        let mut tabs = tabs;
        if let Some(native) = native {
            for tab in tabs.iter_mut().filter(|tab| native_tabs.contains(&tab.id)) {
                tab.history = Some(TabHistory {
                    back: native.history_entry(&tab.id, -1).is_some(),
                    forward: native.history_entry(&tab.id, 1).is_some(),
                });
            }
        }

        tabs.extend(loading);
        tabs.sort_by(|a, b| a.id.cmp(&b.id));
        SessionSnapshot { tabs, active_tab }
    }
}

/// What the client that sends `request`, which may have a page load, shows pages in; and whether
/// the request is about the page it shows.
const fn client_view(request: &Request) -> Option<(ViewportHint, bool)> {
    match request {
        Request::Open {
            viewport: Some(viewport),
            ..
        }
        | Request::Navigate {
            viewport: Some(viewport),
            ..
        } => Some((*viewport, false)),
        Request::NavigateActive {
            viewport: Some(viewport),
            ..
        }
        | Request::FollowLink {
            viewport: Some(viewport),
            ..
        }
        | Request::ActivateAction {
            viewport: Some(viewport),
            ..
        }
        | Request::Reload {
            viewport: Some(viewport),
        }
        | Request::Back {
            viewport: Some(viewport),
        }
        | Request::Forward {
            viewport: Some(viewport),
        }
        | Request::VisualSnapshot { viewport, .. }
        | Request::VisualInput { viewport, .. } => Some((*viewport, true)),
        _ => None,
    }
}

/// Run blocking native-backend work (it waits on a document worker) off the
/// async runtime.
async fn run_blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, NativeError> + Send + 'static,
) -> TabResult<T> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|error| TabError::Other(format!("native backend task failed: {error}")))?
        .map_err(TabError::from)
}

#[cfg(feature = "native")]
fn create_native(config: &NativeBackendConfig) -> TabResult<NativeBrowser> {
    Ok(NativeBrowser::new(config)?)
}

#[cfg(not(feature = "native"))]
fn create_native(_config: &NativeBackendConfig) -> TabResult<NativeBrowser> {
    Err(TabError::Other(
        "this trowser build does not include the native engine; rebuild with the `native` \
         feature or use --backend cdp"
            .to_string(),
    ))
}

fn next_tab_id_after(snapshot: &SessionSnapshot) -> u64 {
    snapshot
        .tabs
        .iter()
        .filter_map(|tab| tab.id.as_str().strip_prefix("tab-"))
        .filter_map(|suffix| suffix.parse::<u64>().ok())
        .max()
        .map_or(0, |value| value.saturating_add(1))
}

/// (Private, so that nobody else can have `server stop` signal another process.)
fn write_pid_file(pid_path: &Path) -> ServerResult<()> {
    let pid = std::process::id().to_string();
    Ok(trowser_private_files::write(pid_path, pid.as_bytes())?)
}

/// Waits until the other side closes `stream` (it has nothing more to say meanwhile).
#[cfg(unix)]
async fn closed(stream: &tokio::net::UnixStream) {
    let mut rest = [0; 64];
    while stream.readable().await.is_ok() {
        match stream.try_read(&mut rest) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
}

async fn remove_pid_file_if_current(pid_path: &Path) -> ServerResult<()> {
    let contents = match tokio::fs::read_to_string(pid_path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if contents.trim() == std::process::id().to_string() {
        remove_if_present(pid_path).await?;
    }
    Ok(())
}

/// Removes a runtime file. `server stop` cleans up the same files while the daemon exits, so
/// one that is gone already is no error.
async fn remove_if_present(path: &Path) -> ServerResult<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn write_ready_file_if_requested(socket_path: &Path) -> ServerResult<()> {
    let Some(ready_path) = std::env::var_os(TROWSER_DAEMON_READY_FILE_ENV) else {
        return Ok(());
    };
    let socket = socket_path.to_string_lossy();
    Ok(trowser_private_files::write(
        Path::new(&ready_path),
        socket.as_bytes(),
    )?)
}

fn error_page(url: &str, error: &str) -> SemanticPage {
    let block = |id, kind| Block::new(BlockId(id), kind).in_region(SemanticRegion::Main);
    SemanticPage {
        url: url.to_string(),
        title: format!("Failed to load: {url}"),
        blocks: vec![
            block(1, BlockKind::heading(1, "Could not load page")),
            block(2, BlockKind::paragraph(format!("URL: {url}"))),
            block(3, BlockKind::paragraph(format!("Reason: {error}"))),
            block(
                4,
                BlockKind::paragraph("Try: r reload · b back · o open a different URL"),
            ),
        ],
        failed: true,
        ..SemanticPage::default()
    }
}

#[cfg(unix)]
async fn write_message<T>(stream: &mut tokio::net::UnixStream, value: &T) -> ServerResult<()>
where
    T: serde::Serialize + Sync,
{
    let bytes = bmux_codec::to_vec(value)?;
    let len = u32::try_from(bytes.len()).map_err(|_| {
        ServerError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ))
    })?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(unix)]
async fn read_message<T>(stream: &mut tokio::net::UnixStream) -> ServerResult<T>
where
    T: serde::de::DeserializeOwned,
{
    let mut len = [0_u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    let mut bytes = vec![0_u8; len];
    stream.read_exact(&mut bytes).await?;
    bmux_codec::from_bytes(&bytes).map_err(ServerError::from)
}

#[cfg(test)]
mod tests {
    use super::{TabEngine, TabEntry, TabLifecycle, TrowserServer, backend_selection};
    use trowser_config::BackendSelection;
    use trowser_ipc::BackendPreference;

    /// `server stop` and the exiting daemon both clean up, in either order.
    #[test]
    fn the_config_decides_who_reaches_private_networks() {
        let rule = |block_private_networks, sites: &[&str]| {
            let mut config = TrowserConfig::default();
            assert!(config.network.block_private_networks);
            config.network.block_private_networks = block_private_networks;
            config.network.private_network_sites = sites.iter().map(ToString::to_string).collect();
            let server = TrowserServer::new(ConfigPaths::resolve(), config);
            server.native_config().private_networks
        };
        let blocked = rule(true, &["example.com"]).expect("a rule");
        assert!(blocked.sites.contains("example.com"));
        assert!(blocked.hint.contains("block_private_networks = false"));
        assert_eq!(rule(false, &[]), None);
    }

    #[tokio::test]
    async fn runtime_files_already_gone_are_no_error() {
        let dir = std::env::temp_dir().join(format!("trowser-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("daemon.pid");
        std::fs::write(&file, std::process::id().to_string()).unwrap();
        super::remove_pid_file_if_current(&file).await.unwrap();
        assert!(!file.exists());
        super::remove_pid_file_if_current(&file).await.unwrap();
        super::remove_if_present(&file).await.unwrap();
        assert!(
            super::remove_if_present(&dir).await.is_err(),
            "other errors are reported"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_selection_prefers_native_and_honours_site_overrides() {
        let file = std::env::temp_dir();
        let local = file.to_str().unwrap();
        let mut browser = trowser_config::BrowserConfig::default();
        browser
            .sites
            .insert("cdp-only.test".to_string(), BackendSelection::Cdp);
        let select =
            |selection, url, native| TabEngine::select_with(&browser, selection, url, native);
        assert_eq!(
            select(BackendSelection::Cdp, "file:///x", true),
            TabEngine::Cdp
        );
        assert_eq!(
            select(BackendSelection::Native, "https://cdp-only.test/", false),
            TabEngine::Native
        );
        assert_eq!(
            select(BackendSelection::Auto, "file:///x.html", false),
            TabEngine::Native
        );
        assert_eq!(
            select(BackendSelection::Auto, local, false),
            TabEngine::Native
        );
        assert_eq!(
            select(BackendSelection::Auto, "https://example.com/", true),
            TabEngine::Native
        );
        assert_eq!(
            select(BackendSelection::Auto, "https://example.com/", false),
            TabEngine::Cdp,
            "builds without the native engine use CDP"
        );
        assert_eq!(
            select(
                BackendSelection::Auto,
                "https://www.cdp-only.test/app",
                true
            ),
            TabEngine::Cdp
        );
        assert_eq!(
            select(BackendSelection::Auto, "about:blank", true),
            TabEngine::Cdp
        );
        assert_eq!(
            backend_selection(BackendPreference::Auto),
            BackendSelection::Auto
        );
    }

    #[test]
    fn hosts_and_typed_urls_are_normalized() {
        use super::{http_host, normalize_target};
        assert_eq!(
            http_host("https://user@Example.com:8443/a?b"),
            Some("Example.com")
        );
        assert_eq!(http_host("http://[::1]:8080/"), Some("[::1]"));
        assert_eq!(http_host("file:///tmp/x"), None);
        assert_eq!(
            normalize_target("example.com/docs"),
            "https://example.com/docs"
        );
        assert_eq!(normalize_target("localhost:3000"), "https://localhost:3000");
        assert_eq!(normalize_target(" https://x.test/ "), "https://x.test/");
        assert_eq!(normalize_target("about:blank"), "about:blank");
        assert_eq!(normalize_target("not a url"), "not a url");
    }

    #[test]
    fn only_automatic_remote_native_tabs_fall_back() {
        let server = TrowserServer::new(ConfigPaths::resolve(), TrowserConfig::default());
        let remote = "https://example.com/";
        assert!(server.may_fall_back(BackendSelection::Auto, TabEngine::Native, remote));
        assert!(!server.may_fall_back(BackendSelection::Native, TabEngine::Native, remote));
        assert!(!server.may_fall_back(BackendSelection::Auto, TabEngine::Cdp, remote));
        assert!(!server.may_fall_back(BackendSelection::Auto, TabEngine::Native, "file:///x.html"));
        let mut config = TrowserConfig::default();
        config.browser.native_fallback = false;
        let server = TrowserServer::new(ConfigPaths::resolve(), config);
        assert!(!server.may_fall_back(BackendSelection::Auto, TabEngine::Native, remote));
    }

    #[test]
    fn restored_tabs_keep_their_backend() {
        use trowser_config::BrowserConfig;
        use trowser_session_models::{TabBackend, TabSummary};
        let browser = BrowserConfig::default();
        let tab = |backend, backend_fallback| TabSummary {
            url: "https://example.com/".to_string(),
            backend,
            backend_fallback,
            ..TabSummary::default()
        };
        let restored =
            |summary: &TabSummary, native| TabEngine::restored(&browser, summary, native);
        assert_eq!(
            restored(&tab(None, false), true),
            None,
            "old sessions choose again"
        );
        assert_eq!(
            restored(&tab(Some(TabBackend::Cdp), false), true),
            Some((TabEngine::Cdp, false))
        );
        assert_eq!(
            restored(&tab(Some(TabBackend::Native), false), true),
            Some((TabEngine::Native, false))
        );
        assert_eq!(
            restored(&tab(Some(TabBackend::Native), true), true),
            Some((TabEngine::Native, true))
        );
        assert_eq!(
            restored(&tab(Some(TabBackend::Native), true), false),
            Some((TabEngine::Cdp, false)),
            "automatic native tabs move to CDP without the native engine"
        );
        assert_eq!(
            restored(&tab(Some(TabBackend::Native), false), false),
            Some((TabEngine::Native, false)),
            "explicit native tabs stay native"
        );
    }

    #[tokio::test]
    async fn session_snapshots_record_each_tabs_backend() {
        use trowser_config::{ConfigPaths, TrowserConfig};
        use trowser_render::SemanticPage;
        use trowser_session_models::{TabBackend, TabId};
        let server = TrowserServer::new(ConfigPaths::resolve(), TrowserConfig::default());
        {
            let mut state = server.state.lock().await;
            for (index, engine) in [TabEngine::Cdp, TabEngine::Native].into_iter().enumerate() {
                state.tabs.insert(
                    TabId::new(format!("tab-{index}")),
                    TabEntry::awake_from_page(
                        SemanticPage {
                            url: format!("https://example.com/{index}"),
                            ..SemanticPage::default()
                        },
                        0,
                        engine,
                    ),
                );
            }
            state.auto_tabs.insert(TabId::new("tab-1"));
        }
        let snapshot = server.snapshot().await;
        let backends = snapshot
            .tabs
            .iter()
            .map(|tab| (tab.backend, tab.backend_fallback))
            .collect::<Vec<_>>();
        assert_eq!(
            backends,
            [
                (Some(TabBackend::Cdp), false),
                (Some(TabBackend::Native), true)
            ]
        );
    }

    #[tokio::test]
    async fn native_tabs_fail_cleanly_without_the_native_engine() {
        if cfg!(feature = "native") {
            return;
        }
        let server = TrowserServer::new(ConfigPaths::resolve(), TrowserConfig::default());
        let tab = TabId::new("tab-9");
        let error = server
            .native_load(
                &tab,
                "file:///nonexistent.html",
                super::HistoryMode::Push,
                None,
            )
            .await
            .expect_err("no native engine in this build");
        assert!(error.to_string().contains("native engine"), "{error}");
    }
    use trowser_config::{ConfigPaths, TrowserConfig};
    use trowser_render::SemanticPage;
    use trowser_session_models::TabId;

    #[tokio::test]
    async fn sleep_excess_tabs_sleeps_lru_inactive_tabs() {
        let mut config = TrowserConfig::default();
        config.resources.max_awake_tabs = Some(1);
        let server = TrowserServer::new(ConfigPaths::resolve(), config);
        let active_tab = TabId::new("tab-2");

        {
            let mut state = server.state.lock().await;
            for index in 0..3 {
                let tab_id = TabId::new(format!("tab-{index}"));
                state.tabs.insert(
                    tab_id,
                    TabEntry::awake_from_page(
                        SemanticPage {
                            url: format!("https://example.com/{index}"),
                            title: format!("tab {index}"),
                            ..SemanticPage::default()
                        },
                        index,
                        TabEngine::Cdp,
                    ),
                );
            }
            state.active_tab = Some(active_tab.clone());
        }

        server.sleep_excess_tabs().await;

        let state = server.state.lock().await;
        let sleeping_tabs = ["tab-0", "tab-1"]
            .into_iter()
            .map(|tab_id| state.tabs.get(&TabId::new(tab_id)).map(|tab| tab.lifecycle))
            .collect::<Vec<_>>();
        let active_lifecycle = state.tabs.get(&active_tab).map(|tab| tab.lifecycle);
        drop(state);

        assert_eq!(
            sleeping_tabs,
            vec![Some(TabLifecycle::Sleeping), Some(TabLifecycle::Sleeping)]
        );
        assert_eq!(active_lifecycle, Some(TabLifecycle::Awake));
    }

    /// Launched with a URL on a profile with saved tabs: the session is
    /// restored (its active tab sleeping), then the URL opens, and it is the
    /// URL's tab that is active, shown, and saved as active.
    #[cfg(feature = "native")]
    #[tokio::test]
    async fn an_opened_url_takes_focus_over_restored_tabs() {
        use trowser_browser_native::path_to_file_url;
        use trowser_session_models::{SessionSnapshot, TabBackend, TabSummary};

        let root =
            std::env::temp_dir().join(format!("trowser-server-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("old.html"), "<title>Old</title><p>Saved tab</p>").unwrap();
        std::fs::write(root.join("new.html"), "<title>New</title><p>Opened now</p>").unwrap();
        let paths = ConfigPaths::rooted(&root.join("profile"));
        let saved = |id: &str, file: &str, active: bool| TabSummary {
            id: TabId::new(id),
            url: path_to_file_url(&root.join(file)),
            title: file.to_string(),
            active,
            sleeping: true,
            backend: Some(TabBackend::Native),
            backend_fallback: false,
            history: None,
        };
        let session = SessionSnapshot {
            tabs: vec![
                saved("tab-0", "old.html", false),
                saved("tab-1", "old.html", true),
            ],
            active_tab: Some(TabId::new("tab-1")),
        };
        std::fs::create_dir_all(paths.session_file().parent().unwrap()).unwrap();
        std::fs::write(paths.session_file(), serde_json::to_vec(&session).unwrap()).unwrap();

        let mut config = TrowserConfig::default();
        config.browser.backend = BackendSelection::Auto;
        config.browser.native_scripts = false;
        let server = TrowserServer::new(paths.clone(), config);
        assert_eq!(
            server.restore_session_from_disk().await.unwrap(),
            Some(TabId::new("tab-1"))
        );
        let super::Response::Opened { tab_id } = server
            .handle_open(path_to_file_url(&root.join("new.html")), None, None)
            .await
        else {
            panic!("open failed");
        };
        assert_eq!(tab_id, TabId::new("tab-2"));
        let super::Response::ActiveSnapshot {
            tab_id: active,
            page,
        } = server.handle_active_snapshot(None).await
        else {
            panic!("no active snapshot");
        };
        assert_eq!(active, tab_id);
        assert_eq!(page.title, "New");
        let saved: SessionSnapshot =
            serde_json::from_slice(&std::fs::read(paths.session_file()).unwrap()).unwrap();
        assert_eq!(saved.active_tab, Some(tab_id));
        assert_eq!(saved.tabs.len(), 3);
        server.shutdown_browser().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A native tab through the daemon paths: open a local file, follow a
    /// link, go back, toggle a disclosure, and sleep and wake the tab.
    #[cfg(feature = "native")]
    #[tokio::test]
    async fn native_tab_opens_navigates_and_wakes() {
        use trowser_browser_native::path_to_file_url;
        use trowser_render::BlockKind;

        let dir =
            std::env::temp_dir().join(format!("trowser-server-native-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<title>Index</title><main><h1>Home</h1><p><a href=\"next.html\">Next</a></p>\
             <details><summary>More</summary><p>Hidden detail</p></details></main>",
        )
        .unwrap();
        std::fs::write(
            dir.join("next.html"),
            "<title>Next</title><h1>Second page</h1>",
        )
        .unwrap();
        let index = path_to_file_url(&dir.join("index.html"));

        let mut config = TrowserConfig::default();
        config.browser.backend = BackendSelection::Auto;
        config.browser.native_scripts = false;
        let server = TrowserServer::new(ConfigPaths::resolve(), config);
        let tab = TabId::new("tab-0");
        let engine = TabEngine::select(
            &server.config.browser,
            server.config.browser.backend,
            &index,
        );
        assert_eq!(engine, TabEngine::Native);
        let page = server
            .open_engine_tab(engine, tab.clone(), &index, None)
            .await
            .expect("open native tab");
        assert_eq!(page.title, "Index");
        server
            .store_page_state_with(tab.clone(), page.clone(), Some(engine))
            .await;

        let link = page.links().into_iter().next().expect("link");
        let next = server
            .activate_action(&tab, link.action_id.as_ref().unwrap(), None)
            .await
            .expect("follow link");
        assert_eq!(next.title, "Next");
        server.store_page_state(tab.clone(), next).await;

        let back = server.back_page(&tab, None).await.expect("back");
        assert_eq!(back.title, "Index");
        server.store_page_state(tab.clone(), back.clone()).await;
        let summary = back
            .blocks
            .iter()
            .find_map(|block| match &block.kind {
                BlockKind::Disclosure { action_id, .. } => action_id.clone(),
                _ => None,
            })
            .expect("disclosure");
        let opened = server
            .activate_action(&tab, &summary, None)
            .await
            .expect("toggle disclosure");
        assert!(
            opened
                .blocks
                .iter()
                .any(|block| block.plain_text().contains("Hidden detail"))
        );

        // A sleeping native tab drops its document and loads it again on use.
        server.close_engine_tabs(std::slice::from_ref(&tab)).await;
        let scrolled = server
            .scroll_page(&tab, 40, None)
            .await
            .expect("wake and scroll");
        assert_eq!(scrolled.title, "Index");
        assert_eq!(scrolled.scroll_y_px, 40);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
