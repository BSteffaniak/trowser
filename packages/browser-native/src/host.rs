//! Tab hosting: where each tab's `bmux_html` document lives.
//!
//! The daemon reaches documents only through [`TabHost`], so the isolation
//! strategy is replaceable. [`ThreadTabHost`] keeps every tab's document in
//! the daemon process, each on its own worker thread (the `bmux_html`
//! document worker). A process-per-site host can implement the same trait
//! later; its requests are plain data ([`LoadRequest`], [`DomEdit`]) so they
//! can cross a process boundary.

use std::collections::BTreeMap;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bmux_html::fetch::{AddressKind, AddressRefusal};
use bmux_html::models::{
    Activation as DocumentActivation, CellRect, DispatchOutcome, ErrorKind, InputEvent, IslandId,
    IslandKind, LayoutSnapshot, NodeId, PagePolicy, PixelSize, RasterImage, RasterIsland, Viewport,
    WindowEvent,
};
use bmux_html::{
    Document, DocumentMatch, DocumentResponse, EarlyLoads, HistoryPlace, HtmlEngine, Page,
    PageHistory, SavedState, SnapshotOffsets, SnapshotRequest, WebStorage,
};
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};
use trowser_browser::{ConsoleLevel, ConsoleStore, InspectRequest, InspectedElement, TabConsole};
use trowser_render::{PageNotice, SemanticPage, SemanticViewport};
use trowser_session_models::{ActionId, TabId};

use crate::NativeError;
use crate::extract::{ActionTarget, CellSize, PageGeometry, TabIds, extract_page};
use crate::fetch::EarlyPage;
use crate::history::DocumentId;
use crate::inspect::{inspect_document, inspection_viewport};
use crate::kept::KeptDocuments;

/// How tabs are isolated from each other and from the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationMode {
    /// Every tab's document runs on its own thread inside the daemon.
    #[default]
    Thread,
    /// Documents of one site share a separate process (not implemented yet).
    Process,
}

/// A document to host in a tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadRequest {
    /// The document URL; relative references resolve against it.
    pub url: String,
    /// The HTML source.
    pub html: String,
    /// The response's header fields; its `Content-Security-Policy` and
    /// `Referrer-Policy` govern the document's fetches.
    pub headers: Vec<(String, String)>,
    /// The HTTP status (CSP violation reports carry it).
    pub status: u16,
    /// Where it came from, if that is known (else its URL counts, and then the internet).
    pub address: Option<AddressKind>,
    /// What it will be shown in, if that is known: its scripts see it, and what can be done
    /// before its stylesheets are all there is done for it.
    pub viewport: Option<SemanticViewport>,
    /// Whether the viewport shows a part of it that scrolls: pages load what is in view first then,
    /// and the rest once it comes near. Else someone reads all of it.
    pub is_viewed: bool,
    /// Where it is in the history of its tab.
    pub place: HistoryPlace,
}

/// A change made to a hosted document on the user's behalf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomEdit {
    /// Activate what an action targets: toggle a disclosure, check a box or
    /// a radio button.
    Activate(ActionTarget),
    /// Replace the value of a text control.
    Input {
        /// The control.
        target: ActionTarget,
        /// Its new value.
        text: String,
    },
}

/// What a document waits for from the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkWait {
    /// Nothing.
    #[default]
    Nothing,
    /// The next piece of a response that is read as it comes, which may have no end.
    Piece,
    /// A response, or all of its body.
    Response,
    /// The document's own scripts and stylesheets: it is not all there yet.
    Document,
}

impl NetworkWait {
    /// Whether something is on its way that has an end.
    #[must_use]
    pub const fn is_loading(self) -> bool {
        matches!(self, Self::Response | Self::Document)
    }
}

/// What running a document's due timers did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TickOutcome {
    /// Whether the document's layout or paint changed, or its page has a new notice.
    pub changed: bool,
    /// The notice of a page whose scripts were stopped, or kept from an address, since it was
    /// last extracted or ticked.
    pub notice: Option<PageNotice>,
    /// Navigations and other activations scripts requested from timers or
    /// animation frames, in order.
    pub activations: Vec<DocumentActivation>,
    /// How long until the document next needs a tick; `None` when nothing
    /// is scheduled.
    pub next_wake: Option<Duration>,
    /// What scripts wait for, whose coming makes the document due as well.
    pub network: NetworkWait,
}

/// Hosts one document per tab.
pub trait TabHost: Send + Sync {
    /// The isolation this host provides.
    fn isolation(&self) -> IsolationMode;

    /// Load `request` into `tab`, replacing any document it had.
    ///
    /// # Errors
    ///
    /// * The engine cannot load the document.
    fn load(&self, tab: &TabId, request: LoadRequest) -> Result<(), NativeError> {
        self.load_begun(tab, request, None, None)
    }

    /// Begins to load the document of `request`, whose source still comes, for `tab`: the
    /// result takes the source as it comes, and [`Self::load_begun`] the result. `None` when
    /// this host loads nothing before all of the source is there.
    fn begin(&self, tab: &TabId, request: &LoadRequest) -> Option<EarlyLoads>;

    /// [`Self::load`] of a document that loads since its source came ([`Self::begin`]). The
    /// document it replaces is kept as `keep`, if that is given and it can be, for
    /// [`Self::come_back`].
    ///
    /// # Errors
    ///
    /// * As [`Self::load`].
    fn load_begun(
        &self,
        tab: &TabId,
        request: LoadRequest,
        early: Option<EarlyPage>,
        keep: Option<DocumentId>,
    ) -> Result<(), NativeError>;

    /// Show the document again that `tab` left as `id`, as it was left. The one it replaces is
    /// kept as `keep`, as in [`Self::load_begun`]. Returns whether `id` was still there; the tab
    /// does not change else.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    fn come_back(
        &self,
        tab: &TabId,
        id: DocumentId,
        keep: Option<DocumentId>,
        place: HistoryPlace,
    ) -> Result<bool, NativeError> {
        let _ = (tab, id, keep, place);
        Ok(false)
    }

    /// Let go of the documents kept for `tab`, except for those that `is_wanted`.
    fn retain_kept(&self, tab: &TabId, is_wanted: &dyn Fn(DocumentId) -> bool) {
        let _ = (tab, is_wanted);
    }

    /// Let go of the documents of all tabs that were left longer than `age` ago. Returns how many
    /// are still kept.
    fn forget_kept(&self, age: Duration) -> usize {
        let _ = age;
        0
    }

    /// The entries that `tab`'s document has in the session history, if they changed more than
    /// `changes` times.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn history_since(&self, tab: &TabId, changes: u64) -> Result<Option<PageHistory>, NativeError>;

    /// What `tab`'s document keeps with each of its entries.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn saved_states(&self, tab: &TabId) -> Result<Vec<SavedState>, NativeError>;

    /// Go `delta` entries in the history of `tab`'s document itself.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn traverse(&self, tab: &TabId, delta: i32) -> Result<(), NativeError>;

    /// Lay `tab`'s document out for `viewport` and extract its semantic page.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails or has crashed.
    fn extract(
        &self,
        tab: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError>;

    /// Let `tab`'s document settle (timers due within the request's
    /// `settle_ms` run), lay it out at the request's viewport and report its
    /// document element with computed styles and border boxes.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails or has crashed.
    fn inspect(
        &self,
        tab: &TabId,
        request: &InspectRequest,
    ) -> Result<Option<InspectedElement>, NativeError>;

    /// What `action` targets in `tab`'s document.
    ///
    /// # Errors
    ///
    /// * The tab has no document.
    fn action_target(
        &self,
        tab: &TabId,
        action: &ActionId,
    ) -> Result<Option<ActionTarget>, NativeError>;

    /// Apply `edit` to `tab`'s document.
    ///
    /// # Errors
    ///
    /// * The tab has no document, the engine fails, or the target does not
    ///   support the edit.
    fn edit(&self, tab: &TabId, edit: DomEdit) -> Result<(), NativeError>;

    /// Lay `tab`'s document out on `viewport` for painting.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails or has crashed.
    fn layout(&self, tab: &TabId, viewport: Viewport) -> Result<Arc<LayoutSnapshot>, NativeError>;

    /// `tab`'s document laid out for print: `@media print` styles, pages from its `@page`
    /// rules and `setup`, each page painted to cells (and pixels when `setup` asks).
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn print(
        &self,
        tab: &TabId,
        setup: bmux_html::PrintSetup,
    ) -> Result<Vec<bmux_html::PrintedPage>, NativeError>;

    /// Deliver `event` (in cells of the latest layout) to `tab`'s document.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails or has crashed.
    fn dispatch(&self, tab: &TabId, event: InputEvent) -> Result<DispatchOutcome, NativeError>;

    /// Find `query` (ASCII case-insensitive) anywhere in `tab`'s latest
    /// layout, text that scroll panes have scrolled away or clip included,
    /// each match with the pane offsets that bring it into view.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn find(&self, tab: &TabId, query: &str) -> Result<Vec<DocumentMatch>, NativeError>;

    /// Scroll the panes around `found` (from [`Self::find`]) so it shows, and
    /// give its bounds in document cells for the view to scroll to. Lay the
    /// document out again afterwards.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn reveal_match(
        &self,
        tab: &TabId,
        found: &DocumentMatch,
    ) -> Result<Option<CellRect>, NativeError>;

    /// Scroll the element fragment `fragment` names into view, anywhere in the
    /// document (scroll panes that hide it scroll to it), and give its bounds
    /// in document cells for the view to scroll to. Lay the document out again
    /// afterwards.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn scroll_to_anchor(
        &self,
        tab: &TabId,
        fragment: &str,
    ) -> Result<Option<CellRect>, NativeError>;

    /// What `tab`'s scripts asked to show outside [`Self::dispatch`] (`window.scrollTo`, say),
    /// since the last call.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn take_reveal(&self, tab: &TabId) -> Result<Option<CellRect>, NativeError>;

    /// Lay out and list only the root content on document rows `rows` of
    /// `tab`'s document (what the view shows; see
    /// `bmux_html::Document::set_root_window`), or all of it (`None`).
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn set_root_window(
        &self,
        tab: &TabId,
        rows: Option<std::ops::Range<u32>>,
    ) -> Result<(), NativeError>;

    /// The value of attribute `name` of element `node` in `tab`'s document.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn attribute(
        &self,
        tab: &TabId,
        node: NodeId,
        name: &str,
    ) -> Result<Option<String>, NativeError>;

    /// Run `tab`'s timers and animation frames that are due now (on the
    /// document's own timeline, which starts when it loads) and report what
    /// that changed and when the document next needs a tick.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn tick(&self, tab: &TabId) -> Result<TickOutcome, NativeError>;

    /// How long until `tab`'s document next needs a [`Self::tick`]; `None`
    /// when nothing is scheduled, as in a page without scripts and in one
    /// whose scripts were stopped at a bound.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn next_wake(&self, tab: &TabId) -> Result<Option<Duration>, NativeError>;

    /// What `tab`'s scripts wait for from the network.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn network_wait(&self, tab: &TabId) -> Result<NetworkWait, NativeError>;

    /// The pixels of `island` (of `tab`'s latest layout) drawn at `size`
    /// (scaled down to the page's island pixel bound), with a content hash.
    /// Pixels are cached per document: images are drawn once per size;
    /// SVG and canvas islands again after the document changed.
    ///
    /// # Errors
    ///
    /// * The tab has no document, the island has no pixels, or no
    ///   rasterizer can draw it.
    fn rasterize(
        &self,
        tab: &TabId,
        island: &RasterIsland,
        size: PixelSize,
    ) -> Result<(u64, RasterImage), NativeError>;

    /// Tell `tab`'s scripts about a linked tab (its opener, a message from a tab it is
    /// linked with, or that one closed) and return what they requested in response.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn window_event(
        &self,
        tab: &TabId,
        event: WindowEvent,
    ) -> Result<Vec<DocumentActivation>, NativeError> {
        let _ = (tab, event);
        Ok(Vec::new())
    }

    /// Tell `tab`'s scripts the tab is hidden (a background tab) or shown again: its
    /// animation frames pause while hidden. Going to the background also offers the code
    /// its scripts compiled to the process's code cache, so other tabs loading the same
    /// scripts start from it compiled (a document offers on its own only after it has
    /// been ticked a while, and when it closes).
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn set_hidden(&self, tab: &TabId, hidden: bool) -> Result<(), NativeError> {
        let _ = (tab, hidden);
        Ok(())
    }

    /// Offer the code `tab`'s scripts compiled since they loaded or last offered it to
    /// the process's code cache now. Returns whether there was any (always `false` on an
    /// engine without offers, such as `QuickJS`).
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn offer_code(&self, tab: &TabId) -> Result<bool, NativeError> {
        let _ = tab;
        Ok(false)
    }

    /// Drop `tab`'s document. Returns whether it had one.
    fn close(&self, tab: &TabId) -> bool;

    /// The documents of `tab` start with the `sessionStorage` that those of `opener` have: a
    /// window that another opens does.
    fn copy_session(&self, opener: &TabId, tab: &TabId);

    /// Forgets the `sessionStorage` of `tab`, which outlives its documents.
    fn end_session(&self, tab: &TabId);

    /// The tabs that currently hold a document.
    fn tabs(&self) -> Vec<TabId>;
}

/// The host for an isolation mode, which keeps `kept_pages` documents for going back to them.
///
/// # Errors
///
/// * [`IsolationMode::Process`] is not implemented yet.
pub fn host_for(
    mode: IsolationMode,
    engine: HtmlEngine,
    policy: PagePolicy,
    consoles: ConsoleStore,
    kept_pages: usize,
) -> Result<Arc<dyn TabHost>, NativeError> {
    match mode {
        IsolationMode::Thread => {
            let host = ThreadTabHost::new(engine, policy, consoles, kept_pages);
            Ok(Arc::new(host))
        }
        IsolationMode::Process => Err(NativeError::Unsupported(
            "process isolation is not implemented yet; use thread isolation".to_string(),
        )),
    }
}

/// Puts what a document logs into the console of its tab, as it comes: also from a script that
/// does not end.
struct DocumentConsole(TabConsole);

impl bmux_html::ConsoleSink for DocumentConsole {
    fn message(&self, _base: &str, message: &bmux_html::models::ConsoleMessage) {
        use bmux_html::models::ConsoleLevel as Level;
        let level = match message.level {
            Level::Debug => ConsoleLevel::Debug,
            Level::Info => ConsoleLevel::Info,
            Level::Warn => ConsoleLevel::Warn,
            Level::Error => ConsoleLevel::Error,
        };
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let source = message
            .source
            .as_ref()
            .map(|place| format!("{}:{}", place.url, place.line));
        log.log(level, &message.text, source.as_deref());
    }
}

/// Timer ticks an inspection runs while its document settles.
const MAX_SETTLE_TICKS: usize = 64;

/// How long an inspection waits for the requests of its document in all.
const MAX_REQUEST_WAIT: Duration = Duration::from_secs(10);

/// The time between two looks at a document that waits for its requests.
const REQUEST_INTERVAL: Duration = Duration::from_millis(1);

/// One tab's document.
pub struct HostedTab {
    document: Document,
    ids: Mutex<TabIds>,
    /// Bumped whenever input, timers or edits changed the document, so
    /// cached pixels of content scripts can redraw (SVG, canvas) expire.
    revision: AtomicU64,
    /// Island pixels drawn for this document.
    rasters: Mutex<BTreeMap<(IslandId, PixelSize), CachedRaster>>,
    /// Whether scripts ran when last looked at (when they do not any more, that was told).
    scripts: AtomicBool,
    /// Whether it was told that a script was kept from an address.
    told_refusal: AtomicBool,
    /// Its URL when it was loaded.
    url: String,
    /// Whether its server allows to keep it.
    is_storable: bool,
}

/// Whether a response with `headers` may be kept in any way.
fn is_storable(headers: &[(String, String)]) -> bool {
    !headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cache-control")
            && (value.split(',')).any(|directive| directive.trim().eq_ignore_ascii_case("no-store"))
    })
}

impl HostedTab {
    /// Whether the document may be shown again once another took its place: not one that its
    /// server wants kept nowhere, as it may show what only a signed-in user should see.
    pub const fn may_be_kept(&self) -> bool {
        self.is_storable
    }

    /// Tells the document that another takes its place ([`Document::leave`]). Returns whether it
    /// can be kept.
    pub fn leave(&self, keep: bool) -> bool {
        let can_be_kept = self.document.leave(keep).unwrap_or(false);
        if can_be_kept {
            (self.rasters.lock().unwrap_or_else(PoisonError::into_inner)).clear();
            // (As of a hidden tab.)
            let _ = self.document.offer_code();
        }
        can_be_kept
    }

    /// How long until the document next needs a tick.
    fn next_wake(&self) -> Result<Option<Duration>, NativeError> {
        let wake = self
            .document
            .next_wake()
            .map_err(|error| engine_error(&error))?;
        let Some(wake) = wake else {
            return Ok(None);
        };
        let time = self.document.time().map_err(|error| engine_error(&error))?;
        Ok(Some(wake.saturating_sub(time)))
    }

    fn network_wait(&self) -> Result<NetworkWait, NativeError> {
        let is_unfinished = self.document.is_unfinished();
        if is_unfinished.map_err(|error| engine_error(&error))? {
            return Ok(NetworkWait::Document);
        }
        let is_loading = self.document.is_loading();
        if is_loading.map_err(|error| engine_error(&error))? {
            return Ok(NetworkWait::Response);
        }
        let is_receiving = self.document.is_receiving();
        Ok(if is_receiving.map_err(|error| engine_error(&error))? {
            NetworkWait::Piece
        } else {
            NetworkWait::Nothing
        })
    }

    /// Runs what the document has due until it would have to skip more than `settle` of its time
    /// to what is due next. (What its scripts take, and the network, does not count.)
    fn settle(&self, settle: Duration) -> Result<(), NativeError> {
        let deadline = Instant::now() + MAX_REQUEST_WAIT;
        let mut left = settle;
        let mut ticks = 0;
        while ticks < MAX_SETTLE_TICKS {
            let wait = self.next_wake()?;
            if wait.is_none_or(|wait| !wait.is_zero())
                && self.network_wait()?.is_loading()
                && Instant::now() < deadline
            {
                let most = wait.unwrap_or(REQUEST_INTERVAL);
                switchy_thread::thread::sleep(REQUEST_INTERVAL.min(most));
                continue;
            }
            let Some(rest) = wait.and_then(|wait| left.checked_sub(wait)) else {
                break;
            };
            left = rest;
            let time = self.document.time().map_err(|error| engine_error(&error))?;
            let wake = time + wait.unwrap_or_default();
            // (The ticks that load the document's scripts are not its timers'.)
            let is_loading = self.network_wait()? == NetworkWait::Document;
            (self.document.tick(wake)).map_err(|error| engine_error(&error))?;
            if !is_loading || Instant::now() >= deadline {
                ticks += 1;
            }
        }
        Ok(())
    }

    /// Whether the document's scripts were stopped since the last call.
    fn scripts_ended(&self) -> Result<bool, NativeError> {
        if !self.scripts.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let running = self
            .document
            .scripts_running()
            .map_err(|error| engine_error(&error))?;
        self.scripts.store(running, Ordering::Relaxed);
        Ok(!running)
    }

    /// The notice of a script that was kept from an address, once.
    fn refusal(&self) -> Result<Option<PageNotice>, NativeError> {
        if self.told_refusal.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let refusal = (self.document)
            .with_page(|hosted| hosted.assets.refused_address())
            .map_err(|error| engine_error(&error))?;
        (self.told_refusal).store(refusal.is_some(), Ordering::Relaxed);
        Ok(refusal.as_ref().map(address_refused))
    }
}

/// Pixels drawn for one island at one size.
struct CachedRaster {
    /// Hash of the island's layout record when it was drawn.
    shape: u64,
    /// The document revision it was drawn at.
    revision: u64,
    /// Content hash of the pixels.
    hash: u64,
    image: RasterImage,
}

/// Islands whose pixels a document keeps; more empty the cache.
const MAX_CACHED_RASTERS: usize = 256;

/// Hosts each tab's document on its own worker thread inside the daemon.
pub struct ThreadTabHost {
    engine: HtmlEngine,
    policy: PagePolicy,
    consoles: ConsoleStore,
    tabs: Mutex<BTreeMap<TabId, Arc<HostedTab>>>,
    kept: KeptDocuments,
    /// The `sessionStorage` of each tab.
    sessions: Mutex<BTreeMap<TabId, Arc<WebStorage>>>,
}

impl std::fmt::Debug for ThreadTabHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadTabHost")
            .field("tabs", &self.tabs())
            .field("kept", &self.kept.len())
            .finish_non_exhaustive()
    }
}

impl ThreadTabHost {
    /// A host loading documents with `engine` under `policy`. What they log goes to `consoles`.
    /// Of those that are not shown any more it keeps `kept_pages`, of all tabs together.
    #[must_use]
    pub fn new(
        engine: HtmlEngine,
        policy: PagePolicy,
        consoles: ConsoleStore,
        kept_pages: usize,
    ) -> Self {
        Self {
            engine,
            policy,
            consoles,
            tabs: Mutex::new(BTreeMap::new()),
            kept: KeptDocuments::new(kept_pages),
            sessions: Mutex::default(),
        }
    }

    /// `tab` shows `hosted` from now on. What it showed is left, and kept as `keep`.
    fn show(&self, tab: &TabId, hosted: Arc<HostedTab>, keep: Option<DocumentId>) {
        let mut tabs = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        let left = tabs.insert(tab.clone(), hosted);
        drop(tabs);
        if let Some(left) = left {
            self.kept.leave(tab, left, keep);
        }
    }

    /// The engine for the documents of `tab`, which log to its console and share its session.
    fn engine_for(&self, tab: &TabId) -> HtmlEngine {
        let console = DocumentConsole(self.consoles.tab(tab));
        let session = Arc::clone(self.sessions().entry(tab.clone()).or_default());
        (self.engine.clone())
            .with_console(Arc::new(console))
            .with_session_storage(session)
    }

    fn sessions(&self) -> MutexGuard<'_, BTreeMap<TabId, Arc<WebStorage>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tab(&self, tab: &TabId) -> Result<Arc<HostedTab>, NativeError> {
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(tab)
            .cloned()
            .ok_or_else(|| NativeError::UnknownTab(tab.as_str().to_string()))
    }
}

/// The longest host that a notice shows.
const MAX_NOTICE_HOST: usize = 80;

/// The notice of a page of whose scripts one was kept from an address. (Hosts of URLs have no
/// characters that could do something to a terminal.)
fn address_refused(refusal: &AddressRefusal) -> PageNotice {
    let (title, target) = match refusal.address {
        AddressKind::Loopback => (
            "Blocked a request to this computer",
            "a program on this computer",
        ),
        AddressKind::Private | AddressKind::Public => (
            "Blocked a request to your local network",
            "a device on your local network",
        ),
    };
    let site = refusal.site.as_deref();
    let site = site.filter(|site| site.len() <= MAX_NOTICE_HOST);
    PageNotice {
        title: title.to_string(),
        detail: site.map_or_else(
            || {
                format!(
                    "This page tried to reach {target}. The settings private_network_sites and \
                     block_private_networks allow it."
                )
            },
            |site| {
                format!(
                    "{site} tried to reach {target}. To allow it, add \"{site}\" to \
                     private_network_sites."
                )
            },
        ),
        retry: false,
    }
}

/// The notice of a page whose scripts the engine stopped, at a bound or because it failed (builds
/// without a script engine never started any).
fn scripts_stopped() -> Option<PageNotice> {
    cfg!(any(
        feature = "native-scripts",
        feature = "native-scripts-quickjs"
    ))
    .then(|| PageNotice {
        title: "This page's scripts were stopped".to_string(),
        detail: "It took too much memory or time. What it showed stays.".to_string(),
        retry: true,
    })
}

/// The cell grid a semantic viewport (CSS pixels at trowser's 9x18 cell
/// estimate) is laid out on.
fn engine_viewport(viewport: Option<SemanticViewport>) -> Viewport {
    viewport.map_or_else(
        || Viewport::new(100, 40),
        |viewport| {
            let cells = |px: u32, cell: u32| u16::try_from((px / cell).max(1)).unwrap_or(u16::MAX);
            Viewport::new(cells(viewport.width_px, 9), cells(viewport.height_px, 18))
        },
    )
}

/// Lay `document` out on `viewport` and read the geometry extraction needs
/// from the whole document: the layout snapshot holds only what clips and
/// the root window show, and list markers inside a scroll pane (clipped, or
/// scrolled away) still count. Only the markers are painted for it.
fn page_geometry(document: &Document, viewport: Viewport) -> Result<PageGeometry, NativeError> {
    let snapshot = document.layout(viewport);
    if let Some(error) = &snapshot.error {
        return Err(engine_error(error));
    }
    let full = document
        .snapshot(SnapshotRequest::markers(SnapshotOffsets::Origin))
        .map_err(|error| engine_error(&error))?;
    Ok(PageGeometry::from_snapshot(
        full.as_deref().unwrap_or(&snapshot),
        CellSize {
            width: f64::from(viewport.cell_px.width),
            height: f64::from(viewport.cell_px.height),
        },
    ))
}

fn engine_error(error: &bmux_html::models::HtmlError) -> NativeError {
    match error.kind {
        ErrorKind::Crashed => {
            NativeError::Engine(format!("the HTML engine crashed: {}", error.message))
        }
        _ => NativeError::Engine(error.message.clone()),
    }
}

impl TabHost for ThreadTabHost {
    fn isolation(&self) -> IsolationMode {
        IsolationMode::Thread
    }

    fn begin(&self, tab: &TabId, request: &LoadRequest) -> Option<EarlyLoads> {
        // (One that cannot begin says why when it is loaded.)
        self.engine_for(tab)
            .begin_response(
                Some(&request.url),
                self.policy.clone(),
                &DocumentResponse::new(request.status, request.headers.clone())
                    .with_address(request.address),
            )
            .ok()
    }

    fn load_begun(
        &self,
        tab: &TabId,
        request: LoadRequest,
        early: Option<EarlyPage>,
        keep: Option<DocumentId>,
    ) -> Result<(), NativeError> {
        profiling::scope!("native_load");
        let viewport = request.viewport;
        let is_storable = is_storable(&request.headers);
        let console = self.consoles.tab(tab);
        (console.lock().unwrap_or_else(PoisonError::into_inner)).navigated(&request.url);
        let document = match early {
            Some(EarlyPage::Whole(early)) => early.load(&request.html),
            Some(EarlyPage::Open(page)) => page.load(),
            None => self.engine_for(tab).load_response(
                &request.html,
                Some(&request.url),
                self.policy.clone(),
                &DocumentResponse::new(request.status, request.headers)
                    .with_address(request.address),
            ),
        };
        let document = document.map_err(|error| engine_error(&error))?;
        (document.set_history(request.place)).map_err(|error| engine_error(&error))?;
        let scripts = document
            .start(engine_viewport(viewport), request.is_viewed.then_some(0))
            .map_err(|error| engine_error(&error))?;
        let hosted = Arc::new(HostedTab {
            document,
            ids: Mutex::new(TabIds::default()),
            revision: AtomicU64::new(0),
            rasters: Mutex::new(BTreeMap::new()),
            scripts: AtomicBool::new(scripts),
            told_refusal: AtomicBool::new(false),
            url: request.url,
            is_storable,
        });
        self.show(tab, hosted, keep);
        Ok(())
    }

    fn come_back(
        &self,
        tab: &TabId,
        id: DocumentId,
        keep: Option<DocumentId>,
        place: HistoryPlace,
    ) -> Result<bool, NativeError> {
        profiling::scope!("native_come_back");
        let Some(hosted) = self.kept.take(tab, id) else {
            return Ok(false);
        };
        // (What it asked for as it was left is nobody's any more.)
        (hosted.document.take_activations()).map_err(|error| engine_error(&error))?;
        let console = self.consoles.tab(tab);
        (console.lock().unwrap_or_else(PoisonError::into_inner)).navigated(&hosted.url);
        (hosted.document.set_history(place)).map_err(|error| engine_error(&error))?;
        (hosted.document.come_back()).map_err(|error| engine_error(&error))?;
        self.show(tab, hosted, keep);
        Ok(true)
    }

    fn retain_kept(&self, tab: &TabId, is_wanted: &dyn Fn(DocumentId) -> bool) {
        self.kept.retain(tab, is_wanted);
    }

    fn forget_kept(&self, age: Duration) -> usize {
        self.kept.forget_older(age);
        self.kept.len()
    }

    fn history_since(&self, tab: &TabId, changes: u64) -> Result<Option<PageHistory>, NativeError> {
        let hosted = self.tab(tab)?;
        (hosted.document.history_since(changes)).map_err(|error| engine_error(&error))
    }

    fn saved_states(&self, tab: &TabId) -> Result<Vec<SavedState>, NativeError> {
        let hosted = self.tab(tab)?;
        (hosted.document.saved_states()).map_err(|error| engine_error(&error))
    }

    fn traverse(&self, tab: &TabId, delta: i32) -> Result<(), NativeError> {
        let hosted = self.tab(tab)?;
        hosted.revision.fetch_add(1, Ordering::Relaxed);
        (hosted.document.traverse(delta)).map_err(|error| engine_error(&error))
    }

    fn extract(
        &self,
        tab: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError> {
        let hosted = self.tab(tab)?;
        let engine_viewport = engine_viewport(viewport);
        let geometry = page_geometry(&hosted.document, engine_viewport)?;
        let ids = std::mem::take(&mut *hosted.ids.lock().unwrap_or_else(PoisonError::into_inner));
        let (mut page, refusal, ids) = hosted
            .document
            .with_page(move |hosted| {
                let mut ids = ids;
                let assets = hosted.assets.clone();
                let resolve = move |href: &str| assets.resolve_href(href);
                let mut page = hosted.page.borrow_mut();
                let mut page = extract_page(&mut *page, &resolve, &mut ids, &geometry);
                if hosted.script.is_none() && hosted.assets.runs_scripts() {
                    page.notice = scripts_stopped();
                }
                (page, hosted.assets.refused_address(), ids)
            })
            .map_err(|error| engine_error(&error))?;
        *hosted.ids.lock().unwrap_or_else(PoisonError::into_inner) = ids;
        if page.notice.is_some() {
            hosted.scripts.store(false, Ordering::Relaxed);
        } else {
            page.notice = refusal.as_ref().map(address_refused);
            (hosted.told_refusal).store(page.notice.is_some(), Ordering::Relaxed);
        }
        page.viewport = viewport;
        Ok(page)
    }

    fn inspect(
        &self,
        tab: &TabId,
        request: &InspectRequest,
    ) -> Result<Option<InspectedElement>, NativeError> {
        profiling::scope!("native_inspect");
        let hosted = self.tab(tab)?;
        let viewport = inspection_viewport(request);
        // The first layout starts the document's scripts.
        let snapshot = hosted.document.layout(viewport);
        if let Some(error) = &snapshot.error {
            return Err(engine_error(error));
        }
        let settle = std::time::Duration::from_millis(u64::from(request.settle_ms));
        hosted.settle(settle)?;
        let snapshot = hosted.document.layout(viewport);
        if let Some(error) = &snapshot.error {
            return Err(engine_error(error));
        }
        let properties = request.style_properties.clone();
        hosted
            .document
            .with_page(move |hosted| {
                let mut page = hosted.page.borrow_mut();
                inspect_document(&mut *page, &properties)
            })
            .map_err(|error| engine_error(&error))
    }

    fn action_target(
        &self,
        tab: &TabId,
        action: &ActionId,
    ) -> Result<Option<ActionTarget>, NativeError> {
        let hosted = self.tab(tab)?;
        let ids = hosted.ids.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(ids.target(action).cloned())
    }

    fn edit(&self, tab: &TabId, edit: DomEdit) -> Result<(), NativeError> {
        let hosted = self.tab(tab)?;
        hosted.revision.fetch_add(1, Ordering::Relaxed);
        hosted
            .document
            .with_page(move |hosted| {
                let mut page = hosted.page.borrow_mut();
                apply_edit(&mut *page, &edit)
            })
            .map_err(|error| engine_error(&error))?
    }

    fn layout(&self, tab: &TabId, viewport: Viewport) -> Result<Arc<LayoutSnapshot>, NativeError> {
        profiling::scope!("native_visual_layout");
        let hosted = self.tab(tab)?;
        let snapshot = hosted.document.layout(viewport);
        if let Some(error) = &snapshot.error
            && error.kind == ErrorKind::Crashed
        {
            return Err(engine_error(error));
        }
        Ok(snapshot)
    }

    fn dispatch(&self, tab: &TabId, event: InputEvent) -> Result<DispatchOutcome, NativeError> {
        profiling::scope!("native_dispatch");
        let hosted = self.tab(tab)?;
        let outcome = hosted
            .document
            .dispatch(event)
            .map_err(|error| engine_error(&error))?;
        if !outcome.dirty.is_clean() {
            hosted.revision.fetch_add(1, Ordering::Relaxed);
        }
        Ok(outcome)
    }

    fn print(
        &self,
        tab: &TabId,
        setup: bmux_html::PrintSetup,
    ) -> Result<Vec<bmux_html::PrintedPage>, NativeError> {
        profiling::scope!("native_print");
        let hosted = self.tab(tab)?;
        // Scripts run on the first layout: print the document they made.
        let viewport = Viewport::new(80, 24);
        let snapshot = hosted.document.layout(viewport);
        if let Some(error) = &snapshot.error
            && error.kind == ErrorKind::Crashed
        {
            return Err(engine_error(error));
        }
        hosted
            .document
            .paginate(setup)
            .map(Option::unwrap_or_default)
            .map_err(|error| engine_error(&error))
    }

    fn find(&self, tab: &TabId, query: &str) -> Result<Vec<DocumentMatch>, NativeError> {
        profiling::scope!("native_find");
        let hosted = self.tab(tab)?;
        hosted
            .document
            .find_all(query)
            .map_err(|error| engine_error(&error))
    }

    fn reveal_match(
        &self,
        tab: &TabId,
        found: &DocumentMatch,
    ) -> Result<Option<CellRect>, NativeError> {
        let hosted = self.tab(tab)?;
        hosted
            .document
            .reveal_match(found)
            .map_err(|error| engine_error(&error))
    }

    fn scroll_to_anchor(
        &self,
        tab: &TabId,
        fragment: &str,
    ) -> Result<Option<CellRect>, NativeError> {
        let hosted = self.tab(tab)?;
        hosted
            .document
            .scroll_to_anchor(fragment)
            .map_err(|error| engine_error(&error))
    }

    fn take_reveal(&self, tab: &TabId) -> Result<Option<CellRect>, NativeError> {
        let hosted = self.tab(tab)?;
        (hosted.document.take_reveal()).map_err(|error| engine_error(&error))
    }

    fn set_root_window(
        &self,
        tab: &TabId,
        rows: Option<std::ops::Range<u32>>,
    ) -> Result<(), NativeError> {
        let hosted = self.tab(tab)?;
        hosted
            .document
            .set_root_window(rows)
            .map_err(|error| engine_error(&error))
    }

    fn attribute(
        &self,
        tab: &TabId,
        node: NodeId,
        name: &str,
    ) -> Result<Option<String>, NativeError> {
        let hosted = self.tab(tab)?;
        let name = name.to_string();
        hosted
            .document
            .with_page(move |hosted| hosted.page.borrow().attribute(node, &name))
            .map_err(|error| engine_error(&error))
    }

    fn tick(&self, tab: &TabId) -> Result<TickOutcome, NativeError> {
        profiling::scope!("native_tick");
        let hosted = self.tab(tab)?;
        let dirty = hosted
            .document
            // (Its time goes on by itself.)
            .tick(Duration::ZERO)
            .map_err(|error| engine_error(&error))?;
        let activations = hosted
            .document
            .take_activations()
            .map_err(|error| engine_error(&error))?;
        let next_wake = hosted.next_wake()?;
        if !dirty.is_clean() {
            hosted.revision.fetch_add(1, Ordering::Relaxed);
        }
        // (A document whose scripts were stopped has nothing due.)
        let notice = if next_wake.is_none() && hosted.scripts_ended()? {
            scripts_stopped()
        } else {
            hosted.refusal()?
        };
        Ok(TickOutcome {
            changed: !dirty.is_clean() || notice.is_some(),
            notice,
            activations,
            next_wake,
            network: hosted.network_wait()?,
        })
    }

    fn next_wake(&self, tab: &TabId) -> Result<Option<Duration>, NativeError> {
        self.tab(tab)?.next_wake()
    }

    fn network_wait(&self, tab: &TabId) -> Result<NetworkWait, NativeError> {
        self.tab(tab)?.network_wait()
    }

    fn set_hidden(&self, tab: &TabId, hidden: bool) -> Result<(), NativeError> {
        let hosted = self.tab(tab)?;
        hosted
            .document
            .set_hidden(hidden)
            .map_err(|error| engine_error(&error))?;
        if hidden {
            // A background tab compiles little more: hand the rest of the daemon
            // what it compiled now rather than when it closes. Only an
            // optimization: the tab is hidden whether or not it works.
            let _ = hosted.document.offer_code();
        }
        Ok(())
    }

    fn offer_code(&self, tab: &TabId) -> Result<bool, NativeError> {
        self.tab(tab)?
            .document
            .offer_code()
            .map_err(|error| engine_error(&error))
    }

    fn window_event(
        &self,
        tab: &TabId,
        event: WindowEvent,
    ) -> Result<Vec<DocumentActivation>, NativeError> {
        let hosted = self.tab(tab)?;
        hosted
            .document
            .window_event(event)
            .map_err(|error| engine_error(&error))?;
        hosted.revision.fetch_add(1, Ordering::Relaxed);
        hosted
            .document
            .take_activations()
            .map_err(|error| engine_error(&error))
    }

    fn rasterize(
        &self,
        tab: &TabId,
        island: &RasterIsland,
        size: PixelSize,
    ) -> Result<(u64, RasterImage), NativeError> {
        profiling::scope!("native_rasterize");
        let hosted = self.tab(tab)?;
        let revision = hosted.revision.load(Ordering::Relaxed);
        let shape = {
            let mut hasher = std::hash::DefaultHasher::new();
            island.hash(&mut hasher);
            hasher.finish()
        };
        let key = (island.id, size);
        {
            let cache = hosted
                .rasters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = cache.get(&key)
                && cached.shape == shape
                && (island.kind == IslandKind::Image || cached.revision == revision)
            {
                return Ok((cached.hash, cached.image.clone()));
            }
        }
        let image = hosted
            .document
            .rasterize(island.id, size)
            .map_err(|error| engine_error(&error))?;
        let hash = pixel_hash(&image);
        let mut cache = hosted
            .rasters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_RASTERS {
            cache.clear();
        }
        cache.insert(
            key,
            CachedRaster {
                shape,
                revision,
                hash,
                image: image.clone(),
            },
        );
        drop(cache);
        Ok((hash, image))
    }

    fn close(&self, tab: &TabId) -> bool {
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(tab)
            .is_some()
    }

    fn copy_session(&self, opener: &TabId, tab: &TabId) {
        let mut sessions = self.sessions();
        if let Some(copy) = sessions.get(opener).map(|session| session.copied()) {
            sessions.insert(tab.clone(), Arc::new(copy));
        }
    }

    fn end_session(&self, tab: &TabId) {
        self.sessions().remove(tab);
    }

    fn tabs(&self) -> Vec<TabId> {
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }
}

/// FNV-1a over an image's size and pixels: the content hash clients cache
/// island pixels by.
#[must_use]
pub fn pixel_hash(image: &RasterImage) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let size = [
        image.size.width.to_le_bytes(),
        image.size.height.to_le_bytes(),
    ];
    for byte in size.iter().flatten().chain(image.rgba.iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Carry out `edit` on a document.
///
/// # Errors
///
/// * The target does not support the edit, or the DOM rejects it.
pub fn apply_edit(page: &mut dyn Page, edit: &DomEdit) -> Result<(), NativeError> {
    let dom_error = |error: bmux_html::models::HtmlError| NativeError::Engine(error.message);
    match edit {
        DomEdit::Activate(ActionTarget::Disclosure { details }) => {
            if page.attribute(*details, "open").is_some() {
                page.remove_attribute(*details, "open").map_err(dom_error)
            } else {
                page.set_attribute(*details, "open", "").map_err(dom_error)
            }
        }
        DomEdit::Activate(ActionTarget::Control(node)) => {
            match control_type(page, *node).as_str() {
                "checkbox" => {
                    if page.attribute(*node, "checked").is_some() {
                        page.remove_attribute(*node, "checked").map_err(dom_error)
                    } else {
                        page.set_attribute(*node, "checked", "").map_err(dom_error)
                    }
                }
                "radio" => {
                    if let Some(name) = page.attribute(*node, "name") {
                        let group = page
                            .query_selector_all("input[type=radio i]")
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|&other| {
                                page.attribute(other, "name").as_deref() == Some(&name)
                            })
                            .collect::<Vec<_>>();
                        for other in group {
                            page.remove_attribute(other, "checked").map_err(dom_error)?;
                        }
                    }
                    page.set_attribute(*node, "checked", "").map_err(dom_error)
                }
                kind => Err(NativeError::Unsupported(format!(
                    "activating a {kind} control is not supported by the native backend yet"
                ))),
            }
        }
        DomEdit::Activate(ActionTarget::Media(_)) => Err(NativeError::Unsupported(
            "media playback is not supported by the native backend".to_string(),
        )),
        DomEdit::Activate(ActionTarget::Link { url, .. }) => Err(NativeError::Unsupported(
            format!("links navigate rather than edit the document: {url}"),
        )),
        DomEdit::Input {
            target: ActionTarget::Control(node),
            text,
        } => match control_type(page, *node).as_str() {
            "textarea" => page.set_text_content(*node, text).map_err(dom_error),
            "text" | "search" | "email" | "url" | "tel" | "password" | "number" => {
                page.set_attribute(*node, "value", text).map_err(dom_error)
            }
            kind => Err(NativeError::Unsupported(format!(
                "cannot type into a {kind} control"
            ))),
        },
        DomEdit::Input { .. } => Err(NativeError::Unsupported(
            "only text controls accept input".to_string(),
        )),
    }
}

/// `checkbox`, `radio`, `textarea`, `select`, `button`, or an input type.
fn control_type(page: &dyn Page, node: NodeId) -> String {
    match page.tag_name(node).as_deref() {
        Some("input") => page
            .attribute(node, "type")
            .map_or_else(|| "text".to_string(), |kind| kind.to_ascii_lowercase()),
        Some(tag) => {
            let role = page.attribute(node, "role").unwrap_or_default();
            match role.as_str() {
                "checkbox" | "switch" | "radio" | "textbox" | "searchbox" => role,
                _ => tag.to_string(),
            }
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use bmux_html::models::{
        CellPoint, InputEvent, PagePolicy, ScrollGranularity, TextRunKind, Viewport,
    };
    use bmux_html::{HtmlEngine, SnapshotOffsets, SnapshotRequest};
    use trowser_render::SemanticViewport;

    use super::{engine_viewport, page_geometry};

    #[test]
    fn list_markers_inside_a_scrolled_pane_all_count() {
        let items = (1..=30).fold(String::new(), |mut items, n| {
            let _ = write!(items, "<li>Item {n}</li>");
            items
        });
        let html = format!(
            "<!doctype html><h1>Docs</h1>\
             <div style=\"overflow:auto; height:5em\"><ul>{items}</ul></div>"
        );
        let document = HtmlEngine::native()
            .load(&html, None, PagePolicy::default())
            .expect("load");
        let viewport = Viewport::new(100, 40);
        let painted = |document: &bmux_html::Document| {
            document
                .layout(viewport)
                .runs
                .iter()
                .filter(|run| run.kind == TextRunKind::Marker)
                .count()
        };
        // Every item's marker, wherever the pane has it: one marker run each.
        let whole = |document: &bmux_html::Document| {
            document
                .snapshot(SnapshotRequest::markers(SnapshotOffsets::Origin))
                .unwrap()
                .expect("the native engine gives the whole document")
                .runs
                .iter()
                .filter(|run| run.kind == TextRunKind::Marker)
                .count()
        };
        // The pane clips most items, and their markers are not in the layout snapshot.
        assert!(painted(&document) < 30);
        assert_eq!(whole(&document), 30);
        let marked = page_geometry(&document, viewport).unwrap().marked.len();
        assert!(marked >= 30, "{marked} marked");

        // Scrolled to its end, the first items leave the pane's view.
        let pane = document.layout(viewport).scroll_containers[0].rect;
        document
            .dispatch(InputEvent::Scroll {
                point: Some(CellPoint::new(pane.col + 1, pane.row + 1)),
                delta_cols: 0,
                delta_rows: 1,
                granularity: ScrollGranularity::Document,
            })
            .expect("scroll");
        let snapshot = document.layout(viewport);
        assert!(
            snapshot.scroll_containers[0].offset.row > 0,
            "the pane scrolled"
        );
        assert!(painted(&document) < 30);
        assert_eq!(whole(&document), 30);
        assert_eq!(
            page_geometry(&document, viewport).unwrap().marked.len(),
            marked
        );
    }

    #[test]
    fn viewports_map_onto_cells() {
        let viewport = engine_viewport(Some(SemanticViewport::from_terminal_cells(80, 24)));
        assert_eq!((viewport.cols, viewport.rows), (80, 24));
        let default = engine_viewport(None);
        assert_eq!((default.cols, default.rows), (100, 40));
    }
}
