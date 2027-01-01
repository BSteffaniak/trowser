#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Native browser backend for trowser, on `bmux_html`.
//!
//! Instead of driving Chromium, this backend hosts one `bmux_html` document
//! per tab inside the daemon and builds the [`SemanticPage`] straight from the
//! engine's DOM (see [`extract`]). Documents are fetched by [`fetch`]
//! (`http(s)://` through the [`net`] stack: `bmux_web_fetch` over
//! `switchy_http`; `file://` and local paths from disk) under the daemon's
//! redirect, timeout and size limits, with the profile's cookies. Every
//! page's subresource, `fetch()`, XHR and `sendBeacon` request goes through
//! the same stack (CORS, CSP from response headers, cookies, the
//! subresource policy). Documents are hosted behind
//! the [`TabHost`] interface so the isolation mode is replaceable (only
//! [`IsolationMode::Thread`] exists today).
//!
//! # Features
//!
//! * `native-engine` (default): the owned `bmux_html` engine
//!   (`HtmlEngine::native()`: `bmux_html_parser`, `bmux_dom`, `bmux_css`,
//!   `bmux_text`, `bmux_layout`) that loads documents. Without it,
//!   `NativeBrowser::new` is unavailable and hosts must pass an engine to
//!   [`NativeBrowser::with_engine`].
//! * `native-scripts`: page scripts on the owned `bmux_js` engine (through
//!   `bmux_web_api`).
//! * `native-scripts-quickjs`: page scripts on `QuickJS` instead, the
//!   fallback and comparison engine (with both features, `bmux_js` runs them).
//! * `native-images`: inline SVG and SVG images drawn for raster islands.
//!
//! # Memory
//!
//! A native tab costs one document worker thread plus its DOM, style and
//! layout data (and a script heap, bounded by [`ScriptLimits`], when scripts
//! run), far less than a Chromium renderer process. The compiled-script cache
//! and `bmux_js`'s definitions image are the process's, shared by every tab
//! (the cache is bounded by [`ScriptLimits::code_cache_bytes`]). What pages
//! downloaded and may be used again is kept in memory for all tabs of a
//! browser, at most [`NativeBackendConfig::http_cache_bytes`]. No browser
//! process is started.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub use bmux_html::fetch::{AddressKind, PrivateNetworkRule};
use bmux_html::fetch::{FetchConfig, SharedCache};
use bmux_html::models::{
    CellPixels, CellRect, DispatchOutcome, InputEvent, IslandId, IslandSource, LayoutSnapshot,
    NetworkPolicy, NodeId, PagePolicy, PixelSize, RasterImage, ResourceLimits, ScriptPolicy,
    Viewport,
};
use bmux_html::{HistoryPlace, HtmlEngine, NetworkHooks, WebStorage};
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};
use thiserror::Error;
use trowser_browser::{
    BrowserBackend, BrowserBackendKind, BrowserCapabilities, BrowserError, BrowserResult,
    ConsoleLevel, ConsoleStore, ExtractedPage, InspectRequest, NavigateRequest, PageInspection,
};
use trowser_render::{SemanticPage, SemanticViewport};
use trowser_session_models::{ActionId, TabId};

use history::{DocumentId, Entry, History};

mod assets;
pub mod extract;
pub mod fetch;
pub mod form;
mod history;
pub mod host;
#[cfg(feature = "native-http3")]
mod http3_servers;
pub mod inspect;
mod kept;
mod local_storage;
pub mod net;
pub mod visual;

pub use assets::{NativeAssets, SubresourcePolicy};
pub use bmux_html::{DocumentMatch, FindMatch, ScrollTarget};
use local_storage::{LocalStorageFiles, SaveAtEnd};

/// What printing a tab takes and gives ([`NativeBrowser::print`]).
pub mod print {
    pub use bmux_html::models::{CellPixels, ColorScheme};
    pub use bmux_html::{PrintSetup, PrintedPage};
}
pub use extract::{ActionTarget, CellSize, PageGeometry, TabIds, extract_page, page_is_empty};
pub use fetch::{
    ContentKind, EarlyPage, FetchLimits, FetchedDocument, Fetcher, file_url_to_path, is_local_url,
    path_to_file_url,
};
pub use form::{FormBody, FormEnctype, FormMethod, FormSubmission, get_submission_url};
pub use history::HistoryMode;
pub use host::{
    DomEdit, IsolationMode, LoadRequest, NetworkWait, TabHost, ThreadTabHost, TickOutcome,
    host_for, pixel_hash,
};
pub use net::{
    HttpTransport, NativeFetchHost, NetworkWake, ProfileCookies, document_fetch_config,
    subresource_fetch_config, subresource_policy,
};
pub use visual::sanitize_snapshot;

/// Most islands [`NativeBrowser::visual_rasters`] draws for one frame.
pub const MAX_FRAME_ISLANDS: usize = 32;
/// Most pixel bytes [`NativeBrowser::visual_rasters`] returns for one frame.
pub const MAX_FRAME_RASTER_BYTES: usize = 32 * 1024 * 1024;

/// Native backend errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NativeError {
    /// The URL scheme is not one the native backend loads.
    #[error("the native backend cannot load {0}")]
    UnsupportedUrl(String),
    /// The response is not a document (an image, a download, ...).
    #[error("unsupported content: {0}")]
    UnsupportedContent(String),
    /// Fetching failed.
    #[error("fetch failed: {0}")]
    Fetch(String),
    /// The HTML engine failed.
    #[error("HTML engine: {0}")]
    Engine(String),
    /// The tab has no document.
    #[error("unknown tab {0}")]
    UnknownTab(String),
    /// The action id is not known in the tab's document.
    #[error("unknown action {0}")]
    UnknownAction(String),
    /// The operation is not supported by the native backend yet.
    #[error("{0}")]
    Unsupported(String),
}

impl From<NativeError> for BrowserError {
    fn from(error: NativeError) -> Self {
        Self::Backend(error.to_string())
    }
}

/// The files of the cache of downloads. They tell what the user visited, as far as
/// servers allow it to be kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpCacheFiles {
    /// The directory, which is created for the user only.
    pub directory: std::path::PathBuf,
    /// Most bytes the files may take.
    pub bytes: u64,
}

/// Native backend configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeBackendConfig {
    /// Fetch bounds.
    pub limits: FetchLimits,
    /// How tabs are isolated.
    pub isolation: IsolationMode,
    /// Most bytes one page and its frames may hold outside their script heap
    /// (documents, canvases, decoded images, blobs; not layout or styles): a
    /// page that exceeds it stops running scripts and keeps its last render,
    /// and markup past it is left out. `0` sets no limit.
    pub page_memory_bytes: u64,
    /// Most bytes the browser keeps of what its pages downloaded, for all tabs
    /// together (see [`NativeBrowser`]). `0` keeps nothing.
    pub http_cache_bytes: u64,
    /// Where it keeps them for the next run, too; `None`: in memory only.
    pub http_cache_files: Option<HttpCacheFiles>,
    /// The file of the servers known to speak HTTP/3, so that the next run uses it with them from
    /// its first request on (when built with `native-http3`); `None`: in memory only. It tells
    /// what the user visited.
    pub http3_file: Option<std::path::PathBuf>,
    /// The directory where pages' `localStorage` is kept; without it, it lasts as long as the
    /// browser.
    pub local_storage_dir: Option<std::path::PathBuf>,
    /// Most pages that are kept once they are not shown any more, of all tabs together: going
    /// back to them shows them at once, as they were left. Each takes as much memory as a page
    /// in a tab. `0` keeps none.
    pub kept_pages: usize,
    /// Whether page scripts run (when built with `native-scripts` or
    /// `native-scripts-quickjs`).
    pub scripts: bool,
    /// Bounds on page scripts.
    pub script_limits: ScriptLimits,
    /// Which subresources pages may load.
    pub subresources: SubresourcePolicy,
    /// Keeps the scripts of pages from addresses nearer than their own; `None`: they may ask
    /// all.
    pub private_networks: Option<Arc<PrivateNetworkRule>>,
    /// The browser profile's cookie jar, which the daemon owns: navigations,
    /// form submissions and every page's subresource and script fetches
    /// send and store its cookies.
    pub cookies: Arc<ProfileCookies>,
    /// Called when something came for a page's scripts, so that the host can tick it before
    /// it would by itself.
    pub wake: Option<NetworkWake>,
    /// Where what pages log goes. The daemon owns it: it closes a tab's console, not this
    /// backend.
    pub consoles: ConsoleStore,
}

impl NativeBackendConfig {
    /// The default bound on the cache of downloads (64 MiB).
    pub const DEFAULT_HTTP_CACHE_BYTES: u64 = 64 * 1024 * 1024;
    /// How many pages are kept by default.
    pub const DEFAULT_KEPT_PAGES: usize = 4;
}

/// The cache of downloads that `config` asks for.
fn shared_cache(config: &NativeBackendConfig) -> Option<SharedCache> {
    let bytes = usize::try_from(config.http_cache_bytes).unwrap_or(usize::MAX);
    if bytes == 0 {
        return None;
    }
    let on_disk = config
        .http_cache_files
        .as_ref()
        .filter(|files| files.bytes > 0)
        .and_then(|files| {
            trowser_private_files::create_dir_all(&files.directory).ok()?;
            SharedCache::on_disk(&files.directory, files.bytes, bytes).ok()
        });
    // (Where no files can be, pages go without them.)
    Some(on_disk.unwrap_or_else(|| SharedCache::new(bytes)))
}

impl Default for NativeBackendConfig {
    fn default() -> Self {
        Self {
            limits: FetchLimits::default(),
            isolation: IsolationMode::Thread,
            page_memory_bytes: ResourceLimits::DEFAULT_PAGE_MEMORY_BYTES,
            http_cache_bytes: Self::DEFAULT_HTTP_CACHE_BYTES,
            http_cache_files: None,
            http3_file: None,
            local_storage_dir: None,
            kept_pages: Self::DEFAULT_KEPT_PAGES,
            scripts: true,
            script_limits: ScriptLimits::default(),
            subresources: SubresourcePolicy::default(),
            private_networks: Some(Arc::new(PrivateNetworkRule::default())),
            cookies: Arc::new(ProfileCookies::in_memory()),
            wake: None,
            consoles: ConsoleStore::default(),
        }
    }
}

/// Bounds on the page scripts of native tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptLimits {
    /// Largest script heap, in bytes, one document may allocate: a page that
    /// exceeds it stops running scripts and keeps its last render. `0` sets no
    /// limit (to turn scripts off, use [`NativeBackendConfig::scripts`]).
    pub memory_bytes: u64,
    /// Longest CPU time of one script turn (a script, timer, animation frame
    /// or event's listeners) before it is interrupted; later turns still run.
    pub turn: Duration,
    /// Largest cache of compiled scripts, in bytes, all documents of the
    /// process share (`0` turns it off; only `bmux_js` has a settable cache).
    pub code_cache_bytes: u64,
}

impl ScriptLimits {
    /// The default compiled-script cache bound (192 MiB).
    pub const DEFAULT_CODE_CACHE_BYTES: u64 = 192 * 1024 * 1024;
}

impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            memory_bytes: ResourceLimits::DEFAULT_SCRIPT_MEMORY_BYTES,
            turn: Duration::from_millis(ResourceLimits::DEFAULT_SCRIPT_TURN_MS),
            code_cache_bytes: Self::DEFAULT_CODE_CACHE_BYTES,
        }
    }
}

/// The engine's form of a configured memory bound (`0` sets no limit).
const fn memory_bound(bytes: u64) -> u64 {
    if bytes == 0 { u64::MAX } else { bytes }
}

/// What activating an action did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    /// A link: the caller navigates the tab to this URL.
    Navigate(String),
    /// The document changed in place; extract it again.
    Changed,
}

/// The native browser: one hosted `bmux_html` document per tab.
///
/// It is `Send + Sync`; methods take `&self`. Fetching is async
/// ([`Self::fetch`]); committing and extracting block on the tab's document
/// worker, so async callers should run them on a blocking thread.
pub struct NativeBrowser {
    fetcher: Fetcher,
    fetch_host: Arc<NativeFetchHost>,
    host: Arc<dyn TabHost>,
    consoles: ConsoleStore,
    history: Mutex<BTreeMap<TabId, History>>,
    next_document: AtomicU64,
    /// The tabs whose pages are shown in a view that scrolls.
    viewed: Mutex<BTreeSet<TabId>>,
    /// Writes what pages stored when this ends.
    _local_storage: Option<SaveAtEnd>,
}

impl std::fmt::Debug for NativeBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeBrowser")
            .field("isolation", &self.host.isolation())
            .field("tabs", &self.host.tabs())
            .finish_non_exhaustive()
    }
}

impl NativeBrowser {
    /// A native browser on the owned `bmux_html` engine.
    ///
    /// # Errors
    ///
    /// * The configured isolation mode is not implemented.
    #[cfg(feature = "native-engine")]
    pub fn new(config: &NativeBackendConfig) -> Result<Self, NativeError> {
        Self::with_engine(HtmlEngine::native(), config)
    }

    /// A native browser loading documents with `engine` (its asset resolver
    /// and network hooks are replaced by ones applying `config`).
    ///
    /// # Errors
    ///
    /// * The configured isolation mode is not implemented.
    pub fn with_engine(
        engine: HtmlEngine,
        config: &NativeBackendConfig,
    ) -> Result<Self, NativeError> {
        #[cfg(feature = "native-engine")]
        find_fonts();
        let transport =
            HttpTransport::with_http3_file(config.limits.clone(), config.http3_file.clone());
        let fetcher = Fetcher::over(transport, Arc::clone(&config.cookies));
        let resolver = NativeAssets::new(config.limits.max_bytes, config.subresources);
        let fetch_host = Arc::new(NativeFetchHost::new(
            config.subresources.local,
            config.limits.max_bytes,
        ));
        let files = config.local_storage_dir.clone().map(LocalStorageFiles::new);
        let local_storage = files.as_ref().map_or_else(WebStorage::in_memory, |files| {
            WebStorage::kept_by(Arc::clone(files) as Arc<dyn bmux_html::StorageHook>)
        });
        let engine = engine
            .with_web_storage(Arc::new(local_storage))
            .with_resolver(Arc::new(resolver))
            .with_network(NetworkHooks {
                transport: Some(Arc::new(fetcher.transport().clone())),
                streaming: Some(Arc::new(fetcher.transport().clone())),
                sockets: Some(Arc::new(fetcher.transport().clone())),
                wake: config.wake.as_ref().map(NetworkWake::hook),
                spawn: Some(fetcher.transport().spawner()),
                spawn_lasting: Some(fetcher.transport().lasting_spawner()),
                live_time: true,
                host: Some(Arc::clone(&fetch_host) as Arc<dyn bmux_html::fetch::FetchHost>),
                config: Some(FetchConfig {
                    // The engine keeps the sites of pages apart in it.
                    shared_cache: shared_cache(config),
                    ..subresource_fetch_config(
                        config.subresources,
                        config.private_networks.clone(),
                        &config.limits,
                        &config.cookies,
                    )
                }),
            });
        let policy = PagePolicy {
            script: if config.scripts {
                ScriptPolicy::On
            } else {
                ScriptPolicy::Off
            },
            network: if config.subresources.network {
                NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                }
            } else {
                NetworkPolicy::Deny
            },
            limits: ResourceLimits {
                max_asset_bytes: config.limits.max_bytes,
                script_memory_bytes: memory_bound(config.script_limits.memory_bytes),
                page_memory_bytes: memory_bound(config.page_memory_bytes),
                script_turn_ms: u64::try_from(config.script_limits.turn.as_millis())
                    .unwrap_or(u64::MAX),
                ..ResourceLimits::default()
            },
        };
        // The cache is the process's: every tab of the daemon shares it, as it
        // shares the engine's definitions image, so the latest backend's bound
        // applies.
        HtmlEngine::set_script_code_cache_limit(
            usize::try_from(config.script_limits.code_cache_bytes).unwrap_or(usize::MAX),
        );
        Ok(Self {
            fetcher,
            fetch_host,
            host: host_for(
                config.isolation,
                engine,
                policy,
                config.consoles.clone(),
                config.kept_pages,
            )?,
            consoles: config.consoles.clone(),
            history: Mutex::new(BTreeMap::new()),
            next_document: AtomicU64::new(0),
            viewed: Mutex::default(),
            _local_storage: files.map(SaveAtEnd),
        })
    }

    /// The fetch host documents' `file:` and `blob:` fetches reach (blobs
    /// registered here answer `blob:` URLs in every tab).
    #[must_use]
    pub const fn fetch_host(&self) -> &Arc<NativeFetchHost> {
        &self.fetch_host
    }

    /// The cookie jar navigations and page fetches share.
    #[must_use]
    pub const fn cookies(&self) -> &Arc<ProfileCookies> {
        self.fetcher.cookies()
    }

    /// Whether this build includes an engine that loads documents.
    #[must_use]
    pub const fn engine_available() -> bool {
        cfg!(feature = "native-engine")
    }

    /// The isolation the tab host provides.
    #[must_use]
    pub fn isolation(&self) -> IsolationMode {
        self.host.isolation()
    }

    /// Fetch a document under the configured limits.
    ///
    /// # Errors
    ///
    /// * As [`Fetcher::fetch`].
    pub async fn fetch(&self, url: &str) -> Result<FetchedDocument, NativeError> {
        profiling::scope!("native_fetch");
        self.fetcher.fetch(url).await
    }

    /// [`Self::fetch`] for a document that `tab` will show: what it asks for loads already
    /// while the rest of it comes, and it is returned as soon as there is something to show
    /// (without its source then). Both go to [`Self::commit_begun`].
    ///
    /// # Errors
    ///
    /// * As [`Fetcher::fetch`].
    pub async fn fetch_for(
        &self,
        tab: &TabId,
        url: &str,
    ) -> Result<(FetchedDocument, Option<EarlyPage>), NativeError> {
        profiling::scope!("native_fetch");
        let (host, for_tab) = (Arc::clone(&self.host), tab.clone());
        let begin =
            move |document: &FetchedDocument| host.begin(&for_tab, &load_request(document, None));
        let console = self.consoles.tab(tab);
        let failed = move |error: &NativeError| {
            let text = format!("the page is cut off: {error}");
            let mut console = console.lock().unwrap_or_else(PoisonError::into_inner);
            console.log(ConsoleLevel::Error, &text, None);
        };
        self.fetcher.fetch_early(url, begin, failed).await
    }

    /// Host `document` in `tab`, update its history, and extract the page.
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The engine cannot load or lay the document out.
    pub fn commit(
        &self,
        tab: &TabId,
        document: &FetchedDocument,
        history: HistoryMode,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError> {
        self.commit_begun(tab, document, None, history, viewport)
    }

    /// [`Self::commit`] of a document that loads since it came ([`Self::fetch_for`]).
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub fn commit_begun(
        &self,
        tab: &TabId,
        document: &FetchedDocument,
        early: Option<EarlyPage>,
        history: HistoryMode,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError> {
        self.load_begun(tab, document, early, history, viewport)?;
        self.extract(tab, viewport)
    }

    fn load_begun(
        &self,
        tab: &TabId,
        document: &FetchedDocument,
        early: Option<EarlyPage>,
        history: HistoryMode,
        viewport: Option<SemanticViewport>,
    ) -> Result<(), NativeError> {
        let left = self.left_document(tab);
        // (A page that is loaded again is not come back to as it was before.)
        let keep = left.filter(|_| history != HistoryMode::Replace);
        let place = (self.history().get(tab))
            .map(|entries| entries.place(&document.url, history))
            .unwrap_or_default();
        let request = LoadRequest {
            is_viewed: self.viewed().contains(tab),
            place,
            ..load_request(document, viewport)
        };
        (self.host).load_begun(tab, request, early, keep)?;
        let id = self.next_document.fetch_add(1, Ordering::Relaxed);
        self.change_history(tab, |entries| entries.record(&document.url, id, history));
        Ok(())
    }

    /// The document that `tab` shows, as it is called in its history, which has all of its
    /// entries then.
    fn left_document(&self, tab: &TabId) -> Option<DocumentId> {
        self.follow_document(tab).ok()?;
        self.history()
            .get(tab)?
            .current()
            .map(|entry| entry.document)
    }

    fn load(
        &self,
        tab: &TabId,
        document: &FetchedDocument,
        history: HistoryMode,
    ) -> Result<(), NativeError> {
        self.load_begun(tab, document, None, history, None)
    }

    /// The navigation a form submission activation in `tab` stands for: its
    /// action (the tab's URL when the form has none), method and fields,
    /// with the `enctype` read from the form element. Blocks on the document
    /// worker. Returns `None` for `method="dialog"`, which does not navigate.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn form_submission(
        &self,
        tab: &TabId,
        form: NodeId,
        action: Option<&str>,
        method: &str,
        fields: Vec<(String, String)>,
    ) -> Result<Option<FormSubmission>, NativeError> {
        let method = match method {
            "post" => FormMethod::Post,
            "dialog" => return Ok(None),
            _ => FormMethod::Get,
        };
        let enctype = match method {
            FormMethod::Post => {
                FormEnctype::parse(self.host.attribute(tab, form, "enctype")?.as_deref())
            }
            FormMethod::Get => FormEnctype::UrlEncoded,
        };
        let action = action
            .filter(|action| !action.is_empty())
            .map(str::to_string)
            .or_else(|| self.current_url(tab))
            .unwrap_or_default();
        Ok(Some(FormSubmission {
            action,
            method,
            enctype,
            fields,
        }))
    }

    /// Fetch the document a form submission navigates to: a GET of the
    /// action with the fields as its query, or a POST of the encoded fields
    /// (redirects are followed; see [`Fetcher::post`]). Commit it with
    /// [`Self::commit`] and [`HistoryMode::Push`] to add a history entry.
    ///
    /// # Errors
    ///
    /// * As [`Fetcher::fetch`].
    pub async fn submit(
        &self,
        submission: &FormSubmission,
    ) -> Result<FetchedDocument, NativeError> {
        profiling::scope!("native_submit");
        match submission.method {
            FormMethod::Get => self.fetcher.fetch(&submission.get_url()).await,
            FormMethod::Post => {
                self.fetcher
                    .post(&submission.post_url(), submission.body())
                    .await
            }
        }
    }

    /// Extract `tab`'s current page. Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails.
    pub fn extract(
        &self,
        tab: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError> {
        self.host.extract(tab, viewport)
    }

    /// Inspect `tab`'s document for differential testing: its DOM, computed
    /// styles and border boxes at the request's viewport (after timers due
    /// within `settle_ms` run), and the semantic page extracted from it.
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails.
    pub fn inspect(
        &self,
        tab: &TabId,
        request: &InspectRequest,
    ) -> Result<PageInspection, NativeError> {
        let root = self.host.inspect(tab, request)?;
        let page = self.extract(
            tab,
            Some(SemanticViewport {
                width_px: request.viewport_width_px,
                height_px: request.viewport_height_px,
            }),
        )?;
        Ok(PageInspection {
            url: self.current_url(tab).unwrap_or_else(|| page.url.clone()),
            request: request.clone(),
            root,
            page,
        })
    }

    /// Fetch and host `url` in `tab` from synchronous code, without
    /// extracting it.
    ///
    /// # Errors
    ///
    /// * As [`Fetcher::fetch_blocking`], or the engine cannot load the
    ///   document.
    pub fn load_blocking(&self, tab: &TabId, url: &str) -> Result<(), NativeError> {
        let document = self.fetcher.fetch_blocking(url)?;
        self.load(tab, &document, HistoryMode::Push)
    }

    /// Fetch, commit and extract `url` in `tab` from synchronous code.
    ///
    /// # Errors
    ///
    /// * As [`Fetcher::fetch_blocking`] and [`Self::commit`].
    pub fn open_blocking(
        &self,
        tab: &TabId,
        url: &str,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError> {
        let document = self.fetcher.fetch_blocking(url)?;
        self.commit(tab, &document, HistoryMode::Push, viewport)
    }

    /// Whether the pages that `tab` loads from now on are shown in a view that scrolls, of the
    /// height of the viewport they are committed for, or read as a whole (unless said, they are).
    pub fn set_viewed(&self, tab: &TabId, is_viewed: bool) {
        let mut viewed = self.viewed();
        if is_viewed {
            viewed.insert(tab.clone());
        } else {
            viewed.remove(tab);
        }
    }

    fn viewed(&self) -> MutexGuard<'_, BTreeSet<TabId>> {
        self.viewed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The current URL of `tab`.
    #[must_use]
    pub fn current_url(&self, tab: &TabId) -> Option<String> {
        (self.history().get(tab)?.current()).map(|entry| entry.url.clone())
    }

    /// The history entry `delta` steps from `tab`'s current one (negative is
    /// back), with its index for [`HistoryMode::Traverse`].
    #[must_use]
    pub fn history_entry(&self, tab: &TabId, delta: isize) -> Option<(usize, String)> {
        (self.history().get(tab))
            .and_then(|history| history.at(delta))
            .map(|(index, entry)| (index, entry.url.clone()))
    }

    /// Go `delta` entries in `tab`'s history without loading anything: within its document
    /// (`popstate` fires), or to one that is kept since the tab left it, as it was left. Returns
    /// its page; `None` if the entry ([`Self::history_entry`]) has to be loaded, or there is none.
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn traverse(
        &self,
        tab: &TabId,
        delta: isize,
        viewport: Option<SemanticViewport>,
    ) -> Result<Option<SemanticPage>, NativeError> {
        profiling::scope!("native_traverse");
        if !self.has_tab(tab) {
            return Ok(None);
        }
        let current = self.left_document(tab);
        let target = (self.history().get(tab))
            .and_then(|history| history.at(delta))
            .map(|(index, entry)| (index, entry.document));
        let Some((target, document)) = target else {
            return Ok(None);
        };
        let mut steps = delta;
        if current != Some(document) {
            let place = (self.history().get(tab))
                .map(|history| history.place_of(document, target))
                .unwrap_or_default();
            if !self.host.come_back(tab, document, current, place)? {
                return Ok(None);
            }
            steps = 0;
            self.change_history(tab, |history| steps = history.come_back(document, target));
        }
        if let Ok(steps) = i32::try_from(steps)
            && steps != 0
        {
            self.host.traverse(tab, steps)?;
            self.follow_document(tab)?;
        }
        self.extract(tab, viewport).map(Some)
    }

    /// The view of `tab` starts at `row` of its document, where it starts again once the tab comes
    /// back to it.
    pub fn scrolled_to(&self, tab: &TabId, row: u32) {
        if let Some(history) = self.history().get_mut(tab) {
            history.scrolled_to(row);
        }
    }

    /// Where the view of `tab` was when it was at its current entry last; at the start if its page
    /// scrolls by itself (`history.scrollRestoration`).
    #[must_use]
    pub fn scroll_row(&self, tab: &TabId) -> u32 {
        (self.history().get(tab))
            .and_then(History::current)
            .map_or(0, Entry::restored_row)
    }

    /// [`Self::scroll_row`] of the entry `delta` steps from `tab`'s current one
    /// ([`Self::history_entry`]), as far as is known: its page may have more to say until it is left.
    #[must_use]
    pub fn entry_scroll_row(&self, tab: &TabId, delta: isize) -> u32 {
        (self.history().get(tab))
            .and_then(|history| history.at(delta))
            .map_or(0, |(_, entry)| entry.scroll_row)
    }

    /// Where the view of `tab`, which was at `row` of its current entry before that was loaded
    /// again, starts: at the start if its page scrolls by itself (`history.scrollRestoration`).
    #[must_use]
    pub fn restored_row(&self, tab: &TabId, row: u32) -> u32 {
        let restores = (self.history().get(tab))
            .and_then(History::current)
            .is_some_and(|entry| entry.saved.restores_scroll);
        if restores { row } else { 0 }
    }

    /// Let go of the pages kept since they were left longer than `age` ago. Returns how many are
    /// still kept.
    pub fn forget_kept_pages(&self, age: Duration) -> usize {
        self.host.forget_kept(age)
    }

    fn history(&self) -> MutexGuard<'_, BTreeMap<TabId, History>> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the history of `tab`. Documents that it does not lead to any more go.
    fn change_history(&self, tab: &TabId, change: impl FnOnce(&mut History)) {
        let mut all = self.history();
        let history = all.entry(tab.clone()).or_default();
        change(history);
        let history = history.clone();
        drop(all);
        self.host
            .retain_kept(tab, &|document| history.leads_to(document));
    }

    /// Takes the entries that `tab`'s document has now, and what it keeps with them, into its history. Returns whether they
    /// changed.
    fn follow_document(&self, tab: &TabId) -> Result<bool, NativeError> {
        let seen = (self.history().get(tab)).map_or(0, History::seen_changes);
        let Some(page) = self.host.history_since(tab, seen)? else {
            return Ok(false);
        };
        // (Now, so that nobody has to wait for the page when it goes.)
        let saved = self.host.saved_states(tab)?;
        self.change_history(tab, |history| {
            history.follow(page);
            history.save(saved);
        });
        Ok(true)
    }
}

fn load_request(document: &FetchedDocument, viewport: Option<SemanticViewport>) -> LoadRequest {
    LoadRequest {
        url: document.url.clone(),
        html: document.html(),
        headers: document.headers.clone(),
        status: document.status,
        address: document.address,
        viewport,
        is_viewed: false,
        place: HistoryPlace::default(),
    }
}

impl NativeBrowser {
    /// Activate `action` in `tab`: a link reports where to navigate; a
    /// disclosure, checkbox or radio button changes the document in place.
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab or action is unknown, or the target cannot be activated by
    ///   the native backend yet (form submission, media playback).
    pub fn activate(&self, tab: &TabId, action: &ActionId) -> Result<Activation, NativeError> {
        let target = self
            .host
            .action_target(tab, action)?
            .ok_or_else(|| NativeError::UnknownAction(action.as_str().to_string()))?;
        if let ActionTarget::Link { url, .. } = target {
            return Ok(Activation::Navigate(url));
        }
        self.host.edit(tab, DomEdit::Activate(target))?;
        Ok(Activation::Changed)
    }

    /// Replace the value of the text control `action` targets in `tab`.
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab or action is unknown, or the target is not a text control.
    pub fn input_text(
        &self,
        tab: &TabId,
        action: &ActionId,
        text: &str,
    ) -> Result<(), NativeError> {
        let target = self
            .host
            .action_target(tab, action)?
            .ok_or_else(|| NativeError::UnknownAction(action.as_str().to_string()))?;
        self.host.edit(
            tab,
            DomEdit::Input {
                target,
                text: text.to_string(),
            },
        )
    }

    /// What `tab`'s scripts asked to show since the last call, outside of input events
    /// (`window.scrollTo`, say): cells of the document for the view to scroll to. Blocks on the
    /// document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn take_reveal(
        &self,
        tab: &TabId,
    ) -> Result<Option<bmux_html::models::CellRect>, NativeError> {
        self.host.take_reveal(tab)
    }

    /// Lay `tab`'s document out on a `cols` x `rows` cell viewport for visual
    /// page mode, with every page-controlled string sanitized. Blocks on the
    /// document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn visual_layout(
        &self,
        tab: &TabId,
        cols: u16,
        rows: u16,
    ) -> Result<LayoutSnapshot, NativeError> {
        let snapshot = self
            .host
            .layout(tab, Viewport::new(cols.max(1), rows.max(1)))?;
        let mut snapshot = LayoutSnapshot::clone(&snapshot);
        sanitize_snapshot(&mut snapshot);
        Ok(snapshot)
    }

    /// `tab`'s document laid out for print (see [`TabHost::print`]), with every
    /// page-controlled string sanitized. Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn print(
        &self,
        tab: &TabId,
        setup: bmux_html::PrintSetup,
    ) -> Result<Vec<bmux_html::PrintedPage>, NativeError> {
        let mut pages = self.host.print(tab, setup)?;
        for page in &mut pages {
            sanitize_snapshot(&mut page.snapshot);
            if let Some(name) = &mut page.name {
                *name = trowser_render::sanitize_terminal_text(name);
            }
        }
        Ok(pages)
    }

    /// The matches of `query` (ASCII case-insensitive) anywhere in `tab`'s
    /// latest visual layout, in document order: text scroll panes have
    /// scrolled away or clip included, each with the pane offsets that bring
    /// it into view (matches may span runs and wrapped lines of one block).
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn find(&self, tab: &TabId, query: &str) -> Result<Vec<DocumentMatch>, NativeError> {
        self.host.find(tab, query)
    }

    /// Bring the match of `query` in block `context` at byte range `source`
    /// into view: the scroll panes around it scroll so it shows, and its
    /// bounds in document cells come back for the view to scroll to (`None`
    /// when no such match exists any more). Lay the tab out again afterwards.
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn reveal_match(
        &self,
        tab: &TabId,
        query: &str,
        context: NodeId,
        source: &std::ops::Range<u32>,
    ) -> Result<Option<CellRect>, NativeError> {
        let found = self
            .host
            .find(tab, query)?
            .into_iter()
            .find(|found| found.found.context == context && found.found.source == *source);
        found.map_or(Ok(None), |found| self.host.reveal_match(tab, &found))
    }

    /// Scroll the element fragment `fragment` names into view anywhere in
    /// `tab`'s document (scroll panes that hide it scroll to it) and give its
    /// bounds in document cells for the view to scroll to. Lay the tab out
    /// again afterwards. Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn scroll_to_anchor(
        &self,
        tab: &TabId,
        fragment: &str,
    ) -> Result<Option<CellRect>, NativeError> {
        self.host.scroll_to_anchor(tab, fragment)
    }

    /// Lay out and list only the root content on document rows `rows` of
    /// `tab`'s document from its next layout on (what the view shows), or all
    /// of it (`None`).
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn set_root_window(
        &self,
        tab: &TabId,
        rows: Option<std::ops::Range<u32>>,
    ) -> Result<(), NativeError> {
        self.host.set_root_window(tab, rows)
    }

    /// Deliver visual-mode input to `tab`'s document: hit testing, default
    /// actions, focus, text editing and script listeners run in the engine.
    /// Links, form submissions and script navigation come back as
    /// activations for the caller to carry out. Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails.
    pub fn dispatch(&self, tab: &TabId, event: InputEvent) -> Result<DispatchOutcome, NativeError> {
        self.host.dispatch(tab, event)
    }

    /// Run `tab`'s due timers and animation frames (see [`TabHost::tick`]).
    /// Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn tick(&self, tab: &TabId) -> Result<TickOutcome, NativeError> {
        self.host.tick(tab)
    }

    /// How long until `tab` next needs a [`Self::tick`] (see
    /// [`TabHost::next_wake`]). Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn next_wake(&self, tab: &TabId) -> Result<Option<Duration>, NativeError> {
        self.host.next_wake(tab)
    }

    /// What `tab`'s scripts wait for from the network. Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn network_wait(&self, tab: &TabId) -> Result<NetworkWait, NativeError> {
        self.host.network_wait(tab)
    }

    /// Tell `tab`'s scripts the tab is hidden (in the background) or shown (see
    /// [`TabHost::set_hidden`]). Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn set_hidden(&self, tab: &TabId, hidden: bool) -> Result<(), NativeError> {
        self.host.set_hidden(tab, hidden)
    }

    /// Offer the code `tab`'s scripts compiled to the process's code cache now
    /// (see [`TabHost::offer_code`]). Returns whether there was any. Blocks on
    /// the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn offer_code(&self, tab: &TabId) -> Result<bool, NativeError> {
        self.host.offer_code(tab)
    }

    /// The tabs that hold a native document.
    #[must_use]
    pub fn native_tabs(&self) -> Vec<TabId> {
        self.host.tabs()
    }

    /// Tell `tab`'s scripts about a linked tab ([`WindowEvent`]) and return what they asked
    /// for in response (see [`TabHost::window_event`]). Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn window_event(
        &self,
        tab: &TabId,
        event: bmux_html::models::WindowEvent,
    ) -> Result<Vec<bmux_html::models::Activation>, NativeError> {
        self.host.window_event(tab, event)
    }

    /// Follow the URL changes a script made in place (`history.pushState` /
    /// `replaceState`, as single-page apps do when they swap content without
    /// loading a new document): `tab`'s history has the document's entries then.
    /// Returns the new URL when it changed. Blocks on the document worker.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    pub fn sync_script_location(&self, tab: &TabId) -> Result<Option<String>, NativeError> {
        let before = self.current_url(tab);
        if !self.follow_document(tab)? {
            return Ok(None);
        }
        let now = self.current_url(tab);
        Ok(now.filter(|now| before.as_ref() != Some(now)))
    }

    /// Pixels for the islands of `snapshot` (the tab's latest visual layout)
    /// listed in `want`, each drawn at its cell size (the layout's cell
    /// pixel size) with its content hash, for visual mode. Islands without
    /// pixels (no rasterizer, unavailable content) are left out, as are
    /// islands past the per-frame budget ([`MAX_FRAME_ISLANDS`] islands,
    /// [`MAX_FRAME_RASTER_BYTES`] bytes): clients show their alt text.
    /// Blocks on the document worker.
    #[must_use]
    pub fn visual_rasters(
        &self,
        tab: &TabId,
        snapshot: &LayoutSnapshot,
        want: &[IslandId],
    ) -> Vec<(IslandId, u64, RasterImage)> {
        let cell = snapshot
            .viewport
            .map_or(CellPixels::DEFAULT, |viewport| viewport.cell_px);
        let mut bytes = 0usize;
        let mut rasters = Vec::new();
        for island in &snapshot.islands {
            if rasters.len() >= MAX_FRAME_ISLANDS {
                break;
            }
            if island.source != IslandSource::Lazy
                || island.rect.is_empty()
                || !want.contains(&island.id)
                || rasters.iter().any(|(id, _, _)| *id == island.id)
            {
                continue;
            }
            let size = PixelSize::new(
                island.rect.width.saturating_mul(u32::from(cell.width)),
                island.rect.height.saturating_mul(u32::from(cell.height)),
            );
            let Ok((hash, image)) = self.host.rasterize(tab, island, size) else {
                continue;
            };
            bytes = bytes.saturating_add(image.rgba.len());
            if bytes > MAX_FRAME_RASTER_BYTES {
                break;
            }
            rasters.push((island.id, hash, image));
        }
        rasters
    }

    /// Drop `tab`'s document, history and session. Returns whether it had a document.
    pub fn close_tab(&self, tab: &TabId) -> bool {
        self.history().remove(tab);
        self.viewed().remove(tab);
        let had_document = self.sleep_tab(tab);
        self.host.end_session(tab);
        had_document
    }

    /// `opener` opens `tab`, which is about to load: it starts with a copy of its
    /// `sessionStorage`.
    pub fn open_from(&self, opener: &TabId, tab: &TabId) {
        self.host.copy_session(opener, tab);
    }

    /// Drop `tab`'s document, and those kept for it, but not its history: it can be loaded again
    /// and go back. Returns whether it had one.
    pub fn sleep_tab(&self, tab: &TabId) -> bool {
        self.host.retain_kept(tab, &|_| false);
        self.host.close(tab)
    }

    /// Whether `tab` holds a document.
    #[must_use]
    pub fn has_tab(&self, tab: &TabId) -> bool {
        self.host.tabs().contains(tab)
    }
}

/// The capabilities of the native backend.
#[must_use]
pub const fn native_capabilities() -> BrowserCapabilities {
    BrowserCapabilities {
        kind: BrowserBackendKind::Native,
        accessibility_tree: false,
        dom_snapshot: true,
        screenshot: false,
        page_inspection: true,
        console: true,
    }
}

impl BrowserBackend for NativeBrowser {
    fn capabilities(&self) -> BrowserCapabilities {
        native_capabilities()
    }

    fn navigate(&mut self, request: NavigateRequest) -> BrowserResult<()> {
        let document = self.fetcher.fetch_blocking(&request.url)?;
        self.load(&request.tab_id, &document, HistoryMode::Push)?;
        Ok(())
    }

    fn extract_page(&mut self, tab_id: &TabId) -> BrowserResult<ExtractedPage> {
        let page = self.extract(tab_id, None)?;
        Ok(ExtractedPage {
            tab_id: tab_id.clone(),
            page,
        })
    }
}

/// Finds the system's fonts beside the first page, which would wait for that else: it comes over
/// the network meanwhile.
#[cfg(feature = "native-engine")]
fn find_fonts() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        // (Without the thread, the first page finds them itself.)
        let _ = switchy_thread::thread::Builder::new()
            .name("trowser-fonts".to_string())
            .spawn(bmux_html::find_fonts);
    });
}
