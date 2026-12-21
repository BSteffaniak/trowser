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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bmux_html::models::{
    Activation as DocumentActivation, DispatchOutcome, ErrorKind, InputEvent, IslandId, IslandKind,
    LayoutSnapshot, NodeId, PagePolicy, PixelSize, RasterImage, RasterIsland, Viewport,
};
use bmux_html::{Document, DocumentResponse, HtmlEngine, Page};
use switchy_thread::sync::{Mutex, PoisonError};
use trowser_browser::{InspectRequest, InspectedElement};
use trowser_render::{SemanticPage, SemanticViewport};
use trowser_session_models::{ActionId, TabId};

use crate::NativeError;
use crate::extract::{ActionTarget, CellSize, PageGeometry, TabIds, extract_page};
use crate::inspect::{inspect_document, inspection_viewport};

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

/// What running a document's due timers did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TickOutcome {
    /// Whether the document's layout or paint changed.
    pub changed: bool,
    /// Navigations and other activations scripts requested from timers or
    /// animation frames, in order.
    pub activations: Vec<DocumentActivation>,
    /// How long until the document next needs a tick; `None` when nothing
    /// is scheduled.
    pub next_wake: Option<Duration>,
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
    fn load(&self, tab: &TabId, request: LoadRequest) -> Result<(), NativeError>;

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

    /// Deliver `event` (in cells of the latest layout) to `tab`'s document.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine fails or has crashed.
    fn dispatch(&self, tab: &TabId, event: InputEvent) -> Result<DispatchOutcome, NativeError>;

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

    /// The document's current URL (`location.href`), which scripts change
    /// with the History API or fragment navigation.
    ///
    /// # Errors
    ///
    /// * The tab has no document, or the engine has crashed.
    fn location(&self, tab: &TabId) -> Result<String, NativeError>;

    /// Drop `tab`'s document. Returns whether it had one.
    fn close(&self, tab: &TabId) -> bool;

    /// The tabs that currently hold a document.
    fn tabs(&self) -> Vec<TabId>;
}

/// The host for an isolation mode.
///
/// # Errors
///
/// * [`IsolationMode::Process`] is not implemented yet.
pub fn host_for(
    mode: IsolationMode,
    engine: HtmlEngine,
    policy: PagePolicy,
) -> Result<Box<dyn TabHost>, NativeError> {
    match mode {
        IsolationMode::Thread => Ok(Box::new(ThreadTabHost::new(engine, policy))),
        IsolationMode::Process => Err(NativeError::Unsupported(
            "process isolation is not implemented yet; use thread isolation".to_string(),
        )),
    }
}

/// Timer ticks an inspection runs while its document settles.
const MAX_SETTLE_TICKS: usize = 64;

/// One tab's document.
struct HostedTab {
    document: Document,
    ids: Mutex<TabIds>,
    /// The origin of the document's timeline (timers and animation
    /// frames are scheduled in time since the document loaded).
    loaded: Instant,
    /// Bumped whenever input, timers or edits changed the document, so
    /// cached pixels of content scripts can redraw (SVG, canvas) expire.
    revision: AtomicU64,
    /// Island pixels drawn for this document.
    rasters: Mutex<BTreeMap<(IslandId, PixelSize), CachedRaster>>,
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
    tabs: Mutex<BTreeMap<TabId, Arc<HostedTab>>>,
}

impl std::fmt::Debug for ThreadTabHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadTabHost")
            .field("tabs", &self.tabs())
            .finish_non_exhaustive()
    }
}

impl ThreadTabHost {
    /// A host loading documents with `engine` under `policy`.
    #[must_use]
    pub const fn new(engine: HtmlEngine, policy: PagePolicy) -> Self {
        Self {
            engine,
            policy,
            tabs: Mutex::new(BTreeMap::new()),
        }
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

    fn load(&self, tab: &TabId, request: LoadRequest) -> Result<(), NativeError> {
        profiling::scope!("native_load");
        let document = self
            .engine
            .load_response(
                &request.html,
                Some(&request.url),
                self.policy.clone(),
                &DocumentResponse {
                    headers: request.headers,
                },
            )
            .map_err(|error| engine_error(&error))?;
        let hosted = Arc::new(HostedTab {
            document,
            ids: Mutex::new(TabIds::default()),
            loaded: Instant::now(),
            revision: AtomicU64::new(0),
            rasters: Mutex::new(BTreeMap::new()),
        });
        // The previous document (and its worker) is dropped here.
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tab.clone(), hosted);
        Ok(())
    }

    fn extract(
        &self,
        tab: &TabId,
        viewport: Option<SemanticViewport>,
    ) -> Result<SemanticPage, NativeError> {
        let hosted = self.tab(tab)?;
        let engine_viewport = engine_viewport(viewport);
        let snapshot = hosted.document.layout(engine_viewport);
        if let Some(error) = &snapshot.error {
            return Err(engine_error(error));
        }
        let geometry = PageGeometry::from_snapshot(
            &snapshot,
            CellSize {
                width: f64::from(engine_viewport.cell_px.width),
                height: f64::from(engine_viewport.cell_px.height),
            },
        );
        let ids = std::mem::take(&mut *hosted.ids.lock().unwrap_or_else(PoisonError::into_inner));
        let (mut page, ids) = hosted
            .document
            .with_page(move |hosted| {
                let mut ids = ids;
                let assets = hosted.assets.clone();
                let resolve = move |href: &str| assets.resolve_href(href);
                let mut page = hosted.page.borrow_mut();
                let page = extract_page(&mut *page, &resolve, &mut ids, &geometry);
                (page, ids)
            })
            .map_err(|error| engine_error(&error))?;
        *hosted.ids.lock().unwrap_or_else(PoisonError::into_inner) = ids;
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
        for _ in 0..MAX_SETTLE_TICKS {
            match hosted.document.next_wake() {
                Ok(Some(wake)) if wake <= settle => {
                    hosted
                        .document
                        .tick(wake)
                        .map_err(|error| engine_error(&error))?;
                }
                Ok(_) => break,
                Err(error) => return Err(engine_error(&error)),
            }
        }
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
        let now = hosted.loaded.elapsed();
        let dirty = hosted
            .document
            .tick(now)
            .map_err(|error| engine_error(&error))?;
        let activations = hosted
            .document
            .take_activations()
            .map_err(|error| engine_error(&error))?;
        let next_wake = hosted
            .document
            .next_wake()
            .map_err(|error| engine_error(&error))?
            .map(|wake| wake.saturating_sub(hosted.loaded.elapsed()));
        if !dirty.is_clean() {
            hosted.revision.fetch_add(1, Ordering::Relaxed);
        }
        Ok(TickOutcome {
            changed: !dirty.is_clean(),
            activations,
            next_wake,
        })
    }

    fn location(&self, tab: &TabId) -> Result<String, NativeError> {
        let hosted = self.tab(tab)?;
        hosted
            .document
            .location()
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
    use trowser_render::SemanticViewport;

    use super::engine_viewport;

    #[test]
    fn viewports_map_onto_cells() {
        let viewport = engine_viewport(Some(SemanticViewport::from_terminal_cells(80, 24)));
        assert_eq!((viewport.cols, viewport.rows), (80, 24));
        let default = engine_viewport(None);
        assert_eq!((default.cols, default.rows), (100, 40));
    }
}
