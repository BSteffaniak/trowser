//! Visual page mode for native tabs: the daemon lays the tab's document out
//! on the client's cells, sends it as a [`VisualFrame`] (a delta against the
//! frame the client last received when possible), and dispatches the
//! client's input to the document.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use trowser_browser_native::{
    FormSubmission, HistoryMode, NativeBrowser, NetworkWait, TickOutcome,
};
use trowser_ipc::layout::{
    Activation, CellRect, InputEvent, LayoutSnapshot, NodeId, ScrollRequest,
};
use trowser_ipc::{
    IslandRaster, Response, ViewportHint, VisualFrame, VisualImages, VisualMatch, VisualUpdate,
};
use trowser_session_models::TabId;

use crate::{ServerState, TabEngine, TabError, TabResult, TrowserServer, run_blocking};

pub mod news;

/// The frame last sent for a tab, which the next frame may be a delta of.
#[derive(Debug, Clone)]
pub struct VisualBase {
    /// The frame id.
    pub generation: u64,
    /// The snapshot it carried.
    pub snapshot: Arc<LayoutSnapshot>,
    /// The element the document focused, as last reported.
    pub focus: Option<NodeId>,
}

/// What running a tab's due timers did.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tick {
    /// Whether the page changed.
    pub changed: bool,
    /// How long until the document is due again, if it is.
    pub next_wake: Option<Duration>,
    /// What the page's scripts wait for from the network.
    pub network: NetworkWait,
}

/// How long a visual request keeps the daemon ticking its tab's timers.
/// Clients poll at most [`MAX_POLL`] apart while the document has timers,
/// so the lease outlives the gap between polls.
const TICK_LEASE: Duration = Duration::from_secs(5);
/// The shortest gap between two ticks of the focused visual tab, which
/// bounds the CPU a busy animation loop costs (about 30 ticks a second).
const MIN_TICK_INTERVAL: Duration = Duration::from_millis(33);
/// The same for what follows something that came for the page or a client's request, for
/// [`FOLLOW_UP`]: a page that gets its content in several steps shows it sooner.
const MIN_FOLLOW_UP_INTERVAL: Duration = Duration::from_millis(8);
const FOLLOW_UP: Duration = Duration::from_millis(250);
/// How often background tabs are ticked: their timers run at most this often.
const BACKGROUND_TICK: Duration = Duration::from_secs(1);
/// The shortest and longest delay the client is told to wait before asking
/// for the next frame of a document with scheduled timers.
const MIN_POLL: Duration = Duration::from_millis(100);
const MAX_POLL: Duration = Duration::from_secs(1);
/// The longest delay while a page's scripts wait for the network: what comes may change the page.
const NETWORK_POLL: Duration = Duration::from_millis(250);
/// How long after visual input the client keeps polling, so asynchronous work
/// the input started (a single-page app's `fetch` and content swap) shows up
/// even though no timer is scheduled.
const INPUT_SETTLE: Duration = Duration::from_secs(5);

/// The native tab a client shows in visual mode.
#[derive(Debug, Clone)]
pub struct VisualFocus {
    /// The tab.
    pub tab: TabId,
    /// When ticking stops unless another visual request renews it.
    pub lease_until: Instant,
}

/// Runs the focused visual tab's timers and animation frames while the
/// client is idle. Only the active tab, while a client keeps asking for its
/// visual frames, is ticked; background tabs and tabs shown in reader mode
/// are paused (their timers run when they are next shown).
#[derive(Debug, Default)]
pub struct VisualTicker {
    wake: Notify,
    started: AtomicBool,
}

/// What visual input led to, besides a new layout.
#[derive(Debug, Default)]
struct InputResult {
    /// The find query whose matches the frame carries.
    find: Option<String>,
    /// The islands whose pixels the frame carries.
    images: Option<VisualImages>,
    navigated: bool,
    notice: Option<String>,
    reveal: Option<CellRect>,
    focus: Option<NodeId>,
    /// Scrolling the document's own scroll panes could not take.
    unconsumed: Option<ScrollRequest>,
}

/// A find match to scroll the document's panes to ([`trowser_ipc::Request::VisualRevealMatch`]).
#[derive(Debug)]
pub struct RevealMatch {
    /// The find query.
    pub find: String,
    /// The block whose text matched.
    pub context: NodeId,
    /// Byte range of the match in the block's text.
    pub source: std::ops::Range<u32>,
}

/// Where visual input sends the tab.
#[derive(Debug)]
enum Navigation {
    /// A link or script navigation.
    Url(String, HistoryMode),
    /// So many entries in the history, as a script asked.
    Traverse(isize),
    /// A form submission.
    Form(FormSubmission),
}

/// The fragment of `href` when it points into the document at `current`.
fn same_document_fragment<'a>(current: &str, href: &'a str) -> Option<&'a str> {
    let (target, fragment) = href.split_once('#')?;
    let current = current.split('#').next().unwrap_or(current);
    (target.is_empty() || target == current).then_some(fragment)
}

impl TrowserServer {
    /// The active tab, when it runs on the native backend.
    async fn active_native_tab(&self) -> TabResult<TabId> {
        let tab_id = self
            .active_tab_id()
            .await
            .ok_or_else(|| TabError::Other("no active tab".to_string()))?;
        if self.tab_engine(&tab_id).await != TabEngine::Native {
            return Err(TabError::Other(
                "visual mode needs a tab on the native backend (open it with --backend native)"
                    .to_string(),
            ));
        }
        Ok(tab_id)
    }

    pub(crate) async fn handle_visual_snapshot(
        &self,
        viewport: ViewportHint,
        base: Option<u64>,
        find: Option<String>,
        images: Option<VisualImages>,
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            self.renew_tick_lease(&tab_id).await;
            let mut result = InputResult {
                find,
                images,
                ..InputResult::default()
            };
            self.follow_timer_activations(&tab_id, viewport, &mut result)
                .await;
            self.visual_update(&tab_id, viewport, base, result).await
        }
        .await;
        self.ticker.wake();
        visual_response(result)
    }

    pub(crate) async fn handle_visual_reveal_match(
        &self,
        viewport: ViewportHint,
        base: Option<u64>,
        target: RevealMatch,
        images: Option<VisualImages>,
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            self.renew_tick_lease(&tab_id).await;
            let native = self.native_awake(&tab_id, None).await?;
            let find = target.find.clone();
            let reveal = {
                let (native, tab) = (Arc::clone(&native), tab_id.clone());
                let (cols, rows) = (viewport.width_cells, viewport.height_cells);
                run_blocking(move || {
                    // The match's panes as the client saw them: the layout on its cells.
                    native.visual_layout(&tab, cols, rows)?;
                    native.reveal_match(&tab, &target.find, target.context, &target.source)
                })
                .await?
            };
            self.state.lock().await.tab_changed(&tab_id);
            let result = InputResult {
                find: Some(find),
                images,
                reveal,
                ..InputResult::default()
            };
            self.visual_update(&tab_id, viewport, base, result).await
        }
        .await;
        self.ticker.wake();
        visual_response(result)
    }

    pub(crate) async fn handle_print(
        &self,
        tab_id: Option<TabId>,
        settings: trowser_ipc::PrintSettings,
    ) -> Response {
        let result = async {
            let tab_id = match tab_id {
                Some(tab_id) => tab_id,
                None => self.active_native_tab().await?,
            };
            if self.tab_engine(&tab_id).await != TabEngine::Native {
                return Err(TabError::Other(
                    "printing needs a tab on the native backend (open it with --backend native)"
                        .to_string(),
                ));
            }
            let native = self.native_awake(&tab_id, None).await?;
            let px = |v: u32| {
                #[allow(clippy::cast_precision_loss)]
                // Page sizes are far below f32's integer range.
                let v = v as f32;
                v
            };
            let setup = trowser_browser_native::print::PrintSetup {
                page: (px(settings.page_width), px(settings.page_height)),
                margins: settings.margins.map(px),
                cell: trowser_browser_native::print::CellPixels::new(
                    settings.cell_width,
                    settings.cell_height,
                ),
                color_scheme: trowser_browser_native::print::ColorScheme::Light,
                raster: settings
                    .raster_percent
                    .map(|percent| f32::from(percent) / 100.0),
            };
            let pages = run_blocking(move || native.print(&tab_id, setup)).await?;
            Ok(pages
                .into_iter()
                .map(|page| trowser_ipc::PrintedPage {
                    index: u32::try_from(page.index).unwrap_or(u32::MAX),
                    name: page.name,
                    left: page.left,
                    blank: page.blank,
                    size: page.size,
                    margins: page.margins,
                    snapshot: page.snapshot,
                    raster: page.raster,
                })
                .collect())
        }
        .await;
        match result {
            Ok(pages) => Response::Printed { pages },
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    pub(crate) async fn handle_visual_input(
        &self,
        events: Vec<InputEvent>,
        viewport: ViewportHint,
        base: Option<u64>,
        find: Option<String>,
        images: Option<VisualImages>,
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            self.renew_tick_lease(&tab_id).await;
            self.state
                .lock()
                .await
                .visual_settle
                .insert(tab_id.clone(), Instant::now() + INPUT_SETTLE);
            let native = self.native_awake(&tab_id, None).await?;
            let mut result = InputResult {
                find,
                images,
                ..InputResult::default()
            };
            self.follow_timer_activations(&tab_id, viewport, &mut result)
                .await;
            if result.navigated {
                // Input meant for the page a timer navigated away from.
                return self.visual_update(&tab_id, viewport, base, result).await;
            }
            let current = native.current_url(&tab_id).unwrap_or_default();
            // (Pointers are where they are in the view.)
            if let Some(row) = viewport.scroll_row {
                let (native, tab) = (Arc::clone(&native), tab_id.clone());
                let rows = row..row.saturating_add(u32::from(viewport.height_cells));
                run_blocking(move || native.set_root_window(&tab, Some(rows))).await?;
            }
            let mut target = None;
            let mut changed = false;
            for event in events {
                // Input queued behind a navigation belonged to the old page.
                if target.is_some() {
                    break;
                }
                let outcome = {
                    let (native, tab) = (Arc::clone(&native), tab_id.clone());
                    run_blocking(move || native.dispatch(&tab, event)).await?
                };
                result.focus = outcome.focus;
                changed |= !outcome.dirty.is_clean();
                if outcome.reveal.is_some() {
                    result.reveal = outcome.reveal;
                }
                if let Some(rest) = outcome.unconsumed_scroll {
                    result.unconsumed = Some(add_scroll(result.unconsumed, rest));
                }
                target = self
                    .follow_activations(&tab_id, &current, outcome.activations, &mut result)
                    .await;
            }
            if let Some(navigation) = target {
                self.visual_navigate(&tab_id, navigation, viewport, &mut result)
                    .await;
            } else if changed {
                self.mark_semantic_stale(&tab_id).await;
            }
            self.visual_update(&tab_id, viewport, base, result).await
        }
        .await;
        self.ticker.wake();
        visual_response(result)
    }

    /// Carry out what the document reported: same-document fragments scroll
    /// (`result.reveal`); the first link, script navigation or form
    /// submission is returned for the caller to navigate to.
    async fn follow_activations(
        &self,
        tab_id: &TabId,
        current: &str,
        activations: Vec<Activation>,
        result: &mut InputResult,
    ) -> Option<Navigation> {
        let mut target = None;
        for activation in activations {
            if target.is_some() {
                break;
            }
            match activation {
                Activation::Traverse { delta } => {
                    target = isize::try_from(delta).ok().map(Navigation::Traverse);
                }
                Activation::Link { href, .. } => {
                    target = self
                        .visual_link(tab_id, current, href, HistoryMode::Push, result)
                        .await;
                }
                Activation::Navigate { href, replace } => {
                    let history = if replace {
                        HistoryMode::Replace
                    } else {
                        HistoryMode::Push
                    };
                    target = self
                        .visual_link(tab_id, current, href, history, result)
                        .await;
                }
                Activation::Submit {
                    form,
                    action,
                    method,
                    fields,
                } => {
                    let submission = match self.native_browser().await {
                        Ok(native) => {
                            let tab = tab_id.clone();
                            run_blocking(move || {
                                native.form_submission(
                                    &tab,
                                    form,
                                    action.as_deref(),
                                    &method,
                                    fields,
                                )
                            })
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    match submission {
                        Ok(Some(submission)) => target = Some(Navigation::Form(submission)),
                        Ok(None) => {}
                        Err(error) => {
                            result.notice = Some(format!("could not submit the form: {error}"));
                        }
                    }
                }
                Activation::OpenWindow {
                    href,
                    target,
                    noopener,
                    handle,
                } => {
                    // `target` links and `window.open`: a tab (the page keeps this one).
                    result.notice = Some(
                        self.open_window(tab_id, href, target, noopener, handle)
                            .await,
                    );
                }
                Activation::PostMessage {
                    handle,
                    data,
                    target_origin,
                } => {
                    self.post_to_window(tab_id, handle, data, target_origin, 0)
                        .await;
                }
                Activation::CloseWindow { handle } => self.close_window(tab_id, handle).await,
                Activation::Toggled { .. } | Activation::HostMessage { .. } => {}
            }
        }
        target
    }

    /// Where `href` leads from the document at `current`: a fragment of it scrolls there.
    async fn visual_link(
        &self,
        tab_id: &TabId,
        current: &str,
        href: String,
        history: HistoryMode,
        result: &mut InputResult,
    ) -> Option<Navigation> {
        let Some(fragment) = same_document_fragment(current, &href) else {
            return Some(Navigation::Url(href, history));
        };
        result.reveal = self.visual_anchor(tab_id, fragment).await;
        None
    }

    /// Navigate the tab to `navigation`.
    async fn visual_navigate(
        &self,
        tab_id: &TabId,
        navigation: Navigation,
        viewport: ViewportHint,
        result: &mut InputResult,
    ) {
        let viewport = Some(viewport.semantic_viewport());
        let loaded = match &navigation {
            Navigation::Url(url, history) => {
                self.native_load(tab_id, url, *history, viewport).await
            }
            Navigation::Traverse(delta) => self.native_traverse(tab_id, *delta, viewport).await,
            Navigation::Form(submission) => self.native_submit(tab_id, submission, viewport).await,
        };
        match loaded {
            Ok(page) => {
                self.store_page_state(tab_id.clone(), page).await;
                self.forget_visual(tab_id).await;
                result.navigated = true;
                result.focus = None;
            }
            Err(error) => {
                result.notice = Some(match navigation {
                    Navigation::Url(url, _) => format!("could not open {url}: {error}"),
                    Navigation::Traverse(_) => format!("could not go there: {error}"),
                    Navigation::Form(submission) => {
                        format!("could not submit to {}: {error}", submission.action)
                    }
                });
            }
        }
    }

    /// Submit a form from `tab_id` and show the response in it.
    async fn native_submit(
        &self,
        tab_id: &TabId,
        submission: &FormSubmission,
        viewport: Option<trowser_render::SemanticViewport>,
    ) -> TabResult<trowser_render::SemanticPage> {
        let native = self.native_browser().await?;
        let document = native.submit(submission).await?;
        let (tab, engine) = (tab_id.clone(), Arc::clone(&native));
        let page =
            run_blocking(move || engine.commit(&tab, &document, HistoryMode::Push, viewport))
                .await?;
        self.relink_opened(tab_id).await;
        self.finish_page(tab_id, native).await;
        Ok(page)
    }

    /// Lay the tab out and build its frame against `base` when the daemon
    /// still holds that frame.
    async fn visual_update(
        &self,
        tab_id: &TabId,
        viewport: ViewportHint,
        base: Option<u64>,
        mut result: InputResult,
    ) -> TabResult<VisualUpdate> {
        let native = self.native_awake(tab_id, None).await?;
        // (A view that is not where the page that was left was has been scrolled since.)
        let scroll_row = (viewport.scroll_row).map(|row| if result.navigated { 0 } else { row });
        let begun = (self.state.lock().await).begin_frame_of(tab_id, scroll_row);
        let (generation, is_first, show_at) = begun;
        // Catch up on timers due since the last tick, then lay out.
        let find = result.find.clone().filter(|query| !query.is_empty());
        let LaidOut {
            tick,
            snapshot,
            moved,
            found,
            reveal,
        } = {
            let (native, tab) = (Arc::clone(&native), tab_id.clone());
            // Only the root content around the client's view.
            let rows = scroll_row.map(|row| {
                row..(show_at.unwrap_or(row)).saturating_add(u32::from(viewport.height_cells))
            });
            run_blocking(move || lay_out(&native, &tab, viewport, rows, is_first, find)).await?
        };
        self.looks.announce();
        let snapshot = Arc::new(snapshot);
        let matches = found.into_iter().map(visual_match).collect();
        let rasters = match result.images.take() {
            Some(images) => draw_islands(Arc::clone(&native), tab_id, &snapshot, images).await,
            None => Vec::new(),
        };
        let mut state = self.state.lock().await;
        let left = show_at.and_then(|row| {
            state.show_where_left(tab_id, row, snapshot.rows, viewport.height_cells)
        });
        result.reveal = result.reveal.or(reveal).or(left);
        // A layout that stopped below the view goes on at the next frame.
        let next_wake = (snapshot.pending.then_some(Duration::ZERO)).or(tick.next_wake);
        let wake_ms = settle_wake(&state, tab_id, next_wake, tick.network);
        let due = next_frame(&state, tab_id, next_wake);
        state.news.set_due(tab_id, due);
        if tick.changed {
            state.frame_changed(tab_id, generation);
        }
        follow_moved_location(&mut state, tab_id, moved, snapshot.title.as_deref());
        if !tick.activations.is_empty() {
            state
                .visual_pending
                .entry(tab_id.clone())
                .or_default()
                .extend(tick.activations);
        }
        if let Some(tab) = state.tabs.get_mut(tab_id) {
            tab.ticked(tick.changed, tick.notice);
            if result.notice.is_none() {
                result.notice = tab.untold_notice(result.navigated);
            }
        }
        let previous = state.visual.get(tab_id);
        let frame = VisualFrame::delta(
            &snapshot,
            generation,
            previous
                .filter(|previous| Some(previous.generation) == base)
                .map(|previous| (previous.generation, previous.snapshot.as_ref())),
        );
        let focus = if result.navigated {
            None
        } else {
            result
                .focus
                .or_else(|| previous.and_then(|previous| previous.focus))
        };
        state.visual.insert(
            tab_id.clone(),
            VisualBase {
                generation,
                snapshot,
                focus,
            },
        );
        let (url, title) = state
            .tabs
            .get(tab_id)
            .map_or_else(Default::default, |tab| (tab.url.clone(), tab.title.clone()));
        drop(state);
        Ok(VisualUpdate {
            tab_id: tab_id.clone(),
            url,
            title,
            frame,
            focus,
            navigated: result.navigated,
            notice: result.notice,
            reveal: result.reveal,
            matches,
            wake_ms,
            rasters,
            unconsumed_scroll: result.unconsumed,
        })
    }

    /// The cells of the element `fragment` names, its scroll panes scrolled
    /// to it: the document finds it anywhere (frames list only the anchors
    /// their panes show).
    async fn visual_anchor(&self, tab_id: &TabId, fragment: &str) -> Option<CellRect> {
        let native = self.native_browser().await.ok()?;
        let (tab, fragment) = (tab_id.clone(), fragment.to_string());
        run_blocking(move || native.scroll_to_anchor(&tab, &fragment))
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn forget_visual(&self, tab_id: &TabId) {
        let mut state = self.state.lock().await;
        state.visual.remove(tab_id);
        state.tab_changed(tab_id);
    }

    async fn mark_semantic_stale(&self, tab_id: &TabId) {
        let mut state = self.state.lock().await;
        if let Some(tab) = state.tabs.get_mut(tab_id) {
            tab.semantic_stale = true;
        }
        state.tab_changed(tab_id);
    }
}

impl VisualTicker {
    /// Looks at the shown tab now: something came for a page's scripts, or a client's request
    /// is done with it.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }
}

impl TrowserServer {
    /// Keep ticking `tab_id` for [`TICK_LEASE`], starting the ticker on
    /// first use. The caller wakes the ticker once it is done with the tab: until then the
    /// request looks after its timers.
    async fn renew_tick_lease(&self, tab_id: &TabId) {
        self.state.lock().await.visual_focus = Some(VisualFocus {
            tab: tab_id.clone(),
            lease_until: Instant::now() + TICK_LEASE,
        });
        if !self.ticker.started.swap(true, Ordering::SeqCst) {
            let server = self.clone();
            self.lifecycle
                .spawn(async move { server.run_visual_ticker().await });
            let server = self.clone();
            self.lifecycle
                .spawn(async move { server.run_background_ticker().await });
        }
    }

    /// The tab to tick now: the focused visual tab while its lease holds
    /// and it is the active tab.
    async fn ticking_tab(&self) -> Option<(TabId, Duration)> {
        let mut state = self.state.lock().await;
        let focus = state.visual_focus.clone()?;
        let remaining = focus.lease_until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            state.visual_focus = None;
            return None;
        }
        let shown = state.active_tab.as_ref() == Some(&focus.tab)
            && state
                .tabs
                .get(&focus.tab)
                .is_some_and(|tab| tab.engine == TabEngine::Native && !tab.lifecycle.is_sleeping());
        drop(state);
        shown.then_some((focus.tab, remaining))
    }

    /// Tick the focused visual tab whenever its document is due, until the
    /// daemon exits.
    async fn run_visual_ticker(self) {
        let mut follow_up_until = Instant::now();
        loop {
            let Some((tab_id, lease)) = self.ticking_tab().await else {
                self.ticker.wake.notified().await;
                follow_up_until = Instant::now() + FOLLOW_UP;
                continue;
            };
            let gap = if Instant::now() < follow_up_until {
                MIN_FOLLOW_UP_INTERVAL
            } else {
                MIN_TICK_INTERVAL
            };
            let delay = match self.tick_tab(&tab_id).await {
                Ok(Some(wake)) => wake.max(gap).min(lease),
                // Nothing scheduled (or the engine failed): wait for the
                // next visual request, or for the lease to run out.
                Ok(None) | Err(_) => lease,
            };
            // (A page can get responses faster than it should be ticked.)
            tokio::time::sleep(MIN_FOLLOW_UP_INTERVAL.min(delay)).await;
            tokio::select! {
                () = tokio::time::sleep(delay.saturating_sub(MIN_FOLLOW_UP_INTERVAL)) => {}
                () = self.ticker.wake.notified() => {
                    follow_up_until = Instant::now() + FOLLOW_UP;
                }
            }
        }
    }

    /// Keep background native tabs running: once every [`BACKGROUND_TICK`], each native tab
    /// other than the one a client shows is told it is hidden (its animation frames pause)
    /// and ticked, so its timers, microtasks and messages run, throttled as browsers throttle
    /// background tabs. The shown tab is told it shows again. Each tab works in a task of
    /// its own, one at a time, so a tab in a long script turn holds up no other.
    async fn run_background_ticker(self) {
        let mut working: BTreeMap<TabId, tokio::task::JoinHandle<()>> = BTreeMap::new();
        loop {
            tokio::time::sleep(BACKGROUND_TICK).await;
            working.retain(|_, task| !task.is_finished());
            let Ok(native) = self.native_browser().await else {
                continue;
            };
            let shown = self.ticking_tab().await.map(|(tab, _)| tab);
            let (background, unhide) = {
                let mut state = self.state.lock().await;
                let unhide = shown
                    .as_ref()
                    .filter(|tab| !working.contains_key(*tab) && state.hidden_tabs.remove(*tab))
                    .cloned();
                let mut background = Vec::new();
                for tab in native.native_tabs() {
                    let awake = state
                        .tabs
                        .get(&tab)
                        .is_some_and(|entry| !entry.lifecycle.is_sleeping());
                    if awake && Some(&tab) != shown.as_ref() && !working.contains_key(&tab) {
                        let newly = state.hidden_tabs.insert(tab.clone());
                        background.push((tab, newly));
                    }
                }
                drop(state);
                (background, unhide)
            };
            if let Some(tab) = unhide {
                let native = Arc::clone(&native);
                let shown = tab.clone();
                let task = self.lifecycle.spawn(async move {
                    let _ = run_blocking(move || native.set_hidden(&shown, false)).await;
                });
                working.insert(tab, task);
            }
            for (tab, newly) in background {
                let (server, native, hide) = (self.clone(), Arc::clone(&native), tab.clone());
                let task = self.lifecycle.spawn(async move {
                    if newly {
                        let tab = hide.clone();
                        let _ = run_blocking(move || native.set_hidden(&tab, true)).await;
                    }
                    let _ = server.tick_tab(&hide).await;
                });
                working.insert(tab, task);
            }
        }
    }

    /// Run `tab_id`'s due timers, remember what they asked for, and return
    /// how long until the document is due again.
    async fn tick_tab(&self, tab_id: &TabId) -> TabResult<Option<Duration>> {
        Ok(self.tick(tab_id).await?.next_wake)
    }

    /// Run `tab_id`'s due timers and remember what they asked for.
    pub(crate) async fn tick(&self, tab_id: &TabId) -> TabResult<Tick> {
        let native = self.native_browser().await?;
        if !native.has_tab(tab_id) {
            return Ok(Tick::default());
        }
        let tab = tab_id.clone();
        let outcome = run_blocking(move || native.tick(&tab)).await?;
        let mut state = self.state.lock().await;
        if outcome.changed || !outcome.activations.is_empty() {
            state.tab_changed(tab_id);
        }
        if let Some(tab) = state.tabs.get_mut(tab_id) {
            tab.ticked(outcome.changed, outcome.notice);
        }
        drop(state);
        // Messages to linked tabs go now; the rest waits for the tab's next visual request.
        self.route_window_activations(tab_id, outcome.activations, 0)
            .await;
        Ok(Tick {
            changed: outcome.changed,
            next_wake: outcome.next_wake,
            network: outcome.network,
        })
    }

    /// Navigations timers requested since the last request, carried out
    /// now.
    async fn follow_timer_activations(
        &self,
        tab_id: &TabId,
        viewport: ViewportHint,
        result: &mut InputResult,
    ) {
        let pending = self.state.lock().await.visual_pending.remove(tab_id);
        let Some(activations) = pending else {
            return;
        };
        let current = self
            .native_browser()
            .await
            .ok()
            .and_then(|native| native.current_url(tab_id))
            .unwrap_or_default();
        if let Some(navigation) = self
            .follow_activations(tab_id, &current, activations, result)
            .await
        {
            self.visual_navigate(tab_id, navigation, viewport, result)
                .await;
        }
    }
}

/// A tab laid out for a frame.
struct LaidOut {
    tick: TickOutcome,
    snapshot: LayoutSnapshot,
    /// Where a single-page app moved to in place.
    moved: Option<String>,
    /// The matches of what the client looks for.
    found: Vec<trowser_browser_native::DocumentMatch>,
    /// What scripts scrolled to.
    reveal: Option<CellRect>,
}

/// Runs what `tab` has due, then lays it out with the root content of `rows` only.
fn lay_out(
    native: &NativeBrowser,
    tab: &TabId,
    viewport: ViewportHint,
    rows: Option<std::ops::Range<u32>>,
    is_first: bool,
    find: Option<String>,
) -> Result<LaidOut, trowser_browser_native::NativeError> {
    let tick = catch_up(native, tab, is_first)?;
    let moved = native.sync_script_location(tab)?;
    native.set_root_window(tab, rows)?;
    let snapshot = native.visual_layout(tab, viewport.width_cells, viewport.height_cells)?;
    // Matches anywhere in the document, inside scroll panes too.
    let found = find.map_or_else(|| Ok(Vec::new()), |query| native.find(tab, &query))?;
    let reveal = native.take_reveal(tab)?;
    Ok(LaidOut {
        tick,
        snapshot,
        moved,
        found,
        reveal,
    })
}

/// Runs what `tab` has due before a frame. But a page that still loads is shown (`is_first`)
/// before more of its scripts run: it goes on by itself.
fn catch_up(
    native: &NativeBrowser,
    tab: &TabId,
    is_first: bool,
) -> Result<TickOutcome, trowser_browser_native::NativeError> {
    if is_first && native.network_wait(tab)? == NetworkWait::Document {
        return Ok(TickOutcome {
            next_wake: Some(Duration::ZERO),
            network: NetworkWait::Document,
            ..TickOutcome::default()
        });
    }
    native.tick(tab)
}

/// The pixels of the islands `images` asks for, drawn on a blocking thread,
/// without the pixels the client holds.
async fn draw_islands(
    native: Arc<trowser_browser_native::NativeBrowser>,
    tab_id: &TabId,
    snapshot: &Arc<LayoutSnapshot>,
    images: VisualImages,
) -> Vec<IslandRaster> {
    if images.want.is_empty() {
        return Vec::new();
    }
    let (tab, layout, want) = (tab_id.clone(), Arc::clone(snapshot), images.want);
    let drawn = tokio::task::spawn_blocking(move || native.visual_rasters(&tab, &layout, &want))
        .await
        .unwrap_or_default();
    drawn
        .into_iter()
        .map(|(island, hash, image)| IslandRaster {
            island,
            hash,
            pixels: (!images.held.contains(&hash)).then_some(image),
        })
        .collect()
}

/// How many milliseconds the client should wait before asking for the next
/// Unconsumed scrolling from two events in one request: deltas of the same
/// unit add up; a different unit replaces what came before (the later event
/// wins, as the user's last intent).
fn add_scroll(previous: Option<ScrollRequest>, next: ScrollRequest) -> ScrollRequest {
    match previous {
        Some(previous) if previous.granularity == next.granularity => ScrollRequest {
            delta_cols: previous.delta_cols.saturating_add(next.delta_cols),
            delta_rows: previous.delta_rows.saturating_add(next.delta_rows),
            granularity: next.granularity,
        },
        _ => next,
    }
}

/// How soon the client should ask for `tab_id`'s next frame: when its next
/// timer is due, at least every [`NETWORK_POLL`] while its scripts wait for the network, and
/// at least every [`MIN_POLL`] while input is settling.
fn settle_wake(
    state: &ServerState,
    tab_id: &TabId,
    next_wake: Option<Duration>,
    network: NetworkWait,
) -> Option<u32> {
    let next_wake = if network == NetworkWait::Nothing {
        next_wake
    } else {
        Some(next_wake.map_or(NETWORK_POLL, |wake| wake.min(NETWORK_POLL)))
    };
    let settling = is_settling(state, tab_id);
    match (next_wake.map(poll_after), settling) {
        (Some(wake), true) => Some(wake.min(poll_after(MIN_POLL))),
        (None, true) => Some(poll_after(MIN_POLL)),
        (wake, false) => wake,
    }
}

/// When `tab_id`'s next frame is due if nothing comes from the network, for a client that waits
/// in the daemon ([`trowser_ipc::Request::VisualWait`]).
fn next_frame(
    state: &ServerState,
    tab_id: &TabId,
    next_wake: Option<Duration>,
) -> Option<Duration> {
    if is_settling(state, tab_id) {
        Some(MIN_POLL)
    } else {
        next_wake.map(|wake| wake.max(MIN_POLL))
    }
}

/// Whether input came for `tab_id` a moment ago.
fn is_settling(state: &ServerState, tab_id: &TabId) -> bool {
    state
        .visual_settle
        .get(tab_id)
        .is_some_and(|until| Instant::now() < *until)
}

/// Record a URL a script moved `tab_id` to in place (a single-page app's
/// `history.pushState`), with the document's title.
fn follow_moved_location(
    state: &mut ServerState,
    tab_id: &TabId,
    moved: Option<String>,
    title: Option<&str>,
) {
    if let Some(url) = moved
        && let Some(tab) = state.tabs.get_mut(tab_id)
    {
        tab.url = url;
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            title.clone_into(&mut tab.title);
        }
        tab.semantic_stale = true;
    }
}

impl ServerState {
    /// The number of the next frame of `tab`, whether it is the first of its page, and the row it
    /// starts at if the tab came back to the page: not once the client's view, which starts at
    /// `scroll_row`, was scrolled.
    fn begin_frame_of(&mut self, tab: &TabId, scroll_row: Option<u32>) -> (u64, bool, Option<u32>) {
        if scroll_row.is_some_and(|row| row > 0) {
            self.show_at.remove(tab);
        }
        let show_at = self.show_at.get(tab).copied();
        (self.begin_frame(), !self.visual.contains_key(tab), show_at)
    }

    /// What a client whose view has `height` rows has to scroll to, so that it starts at `row`.
    /// `None` while the page, which has `rows` by now, still loads and is not that long.
    fn show_where_left(
        &mut self,
        tab: &TabId,
        row: u32,
        rows: u32,
        height: u16,
    ) -> Option<CellRect> {
        let height = u32::from(height);
        if rows < row.saturating_add(height) && self.finishing.contains_key(tab) {
            return None;
        }
        self.show_at.remove(tab);
        // (Higher than the view, so that it starts there.)
        (row > 0).then(|| CellRect::new(0, row, 1, height.saturating_add(1)))
    }
}

/// A find match in the document as the client gets it.
fn visual_match(found: trowser_browser_native::DocumentMatch) -> VisualMatch {
    VisualMatch {
        hidden: !found.shown(),
        context: found.found.context,
        source: found.found.source,
        rects: found.found.rects,
    }
}

/// frame of a document whose next timer is `wake` away.
fn poll_after(wake: Duration) -> u32 {
    u32::try_from(wake.clamp(MIN_POLL, MAX_POLL).as_millis()).unwrap_or(u32::MAX)
}

fn visual_response(result: TabResult<VisualUpdate>) -> Response {
    match result {
        Ok(update) => Response::Visual(Box::new(update)),
        Err(error) => Response::Error {
            message: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::same_document_fragment;

    #[test]
    fn fragment_links_stay_in_the_document() {
        let page = "https://x.test/a.html#top";
        assert_eq!(
            same_document_fragment(page, "https://x.test/a.html#usage"),
            Some("usage")
        );
        assert_eq!(same_document_fragment(page, "#usage"), Some("usage"));
        assert_eq!(
            same_document_fragment(page, "https://x.test/b.html#usage"),
            None
        );
        assert_eq!(same_document_fragment(page, "https://x.test/a.html"), None);
    }
}

/// A native tab driven through the visual requests: a whole frame, a delta
/// after typing, and a link click that navigates.
#[cfg(all(test, feature = "native"))]
mod native_tests {
    use trowser_browser_native::path_to_file_url;
    use trowser_config::{BackendSelection, ConfigPaths, TrowserConfig};
    use trowser_ipc::layout::{CellPoint, FocusRole, InputEvent, Modifiers};
    use trowser_ipc::{BandUpdate, Request, Response, SettleState, ViewportHint, VisualUpdate};
    use trowser_session_models::TabId;

    use crate::{TabEngine, TrowserServer};

    async fn visual(server: &TrowserServer, request: Request) -> VisualUpdate {
        match server.handle_request(request).await {
            Response::Visual(update) => *update,
            other => panic!("expected a visual frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn visual_frames_follow_input_on_a_native_tab() {
        let filler = "<p>Filler paragraph.</p>".repeat(80);
        let (server, dir) = native_server(
            "visual",
            &format!(
                "<title>Index</title><h1>Home</h1><p><a href=\"next.html\">Next</a></p>\
                 <form><input name=\"q\"></form>{filler}"
            ),
            false,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
                images: None,
            },
        )
        .await;
        assert_eq!(first.frame.base, None);
        assert_eq!(first.title, "Index");
        let snapshot = first.frame.apply(None).expect("whole frame");

        let input = snapshot
            .focusables
            .iter()
            .find(|target| target.role == FocusRole::Input)
            .expect("input")
            .node;
        let focused = visual(
            &server,
            Request::VisualInput {
                events: vec![InputEvent::Focus { node: Some(input) }],
                viewport,
                base: Some(first.frame.generation),
                find: None,
                images: None,
            },
        )
        .await;
        assert_eq!(focused.focus, Some(input));
        let mut base = (
            focused.frame.generation,
            focused.frame.apply(Some(&snapshot)).unwrap(),
        );
        let typed = visual(
            &server,
            Request::VisualInput {
                events: vec![InputEvent::Key {
                    key: "x".to_string(),
                    modifiers: Modifiers::default(),
                }],
                viewport,
                base: Some(base.0),
                find: None,
                images: None,
            },
        )
        .await;
        assert_eq!(typed.frame.base, Some(base.0));
        assert!(
            typed
                .frame
                .bands
                .iter()
                .any(|band| matches!(band, BandUpdate::Keep(_))),
            "typing resent every band"
        );
        base = (
            typed.frame.generation,
            typed.frame.apply(Some(&base.1)).unwrap(),
        );

        let link = base.1.links[0].rects[0];
        let clicked = visual(
            &server,
            Request::VisualInput {
                events: vec![InputEvent::Click {
                    point: CellPoint::new(link.col, link.row),
                }],
                viewport,
                base: Some(base.0),
                find: None,
                images: None,
            },
        )
        .await;
        assert!(clicked.navigated);
        assert_eq!(clicked.title, "Next");
        let next = clicked.frame.apply(Some(&base.1)).expect("apply");
        assert!(next.runs.iter().any(|run| run.text.contains("Second")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Open `index` (with `next.html` beside it) in a native tab through the
    /// daemon internals: the request handlers persist the session in the
    /// user's state directory.
    async fn native_server(
        name: &str,
        index: &str,
        scripts: bool,
    ) -> (TrowserServer, std::path::PathBuf) {
        let mut config = TrowserConfig::default();
        config.browser.native_scripts = scripts;
        native_server_with(name, index, config).await
    }

    async fn native_server_with(
        name: &str,
        index: &str,
        mut config: TrowserConfig,
    ) -> (TrowserServer, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("trowser-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), index).unwrap();
        std::fs::write(dir.join("next.html"), "<title>Next</title><h1>Second</h1>").unwrap();
        config.browser.backend = BackendSelection::Cdp;
        let server = TrowserServer::new(ConfigPaths::resolve(), config);
        let tab = TabId::new("tab-0");
        let url = path_to_file_url(&dir.join("index.html"));
        let page = server
            .open_engine_tab(TabEngine::Native, tab.clone(), &url, None)
            .await
            .expect("open");
        server
            .store_page_state_with(tab, page, Some(TabEngine::Native))
            .await;
        (server, dir)
    }

    fn page_text(server_native: &trowser_browser_native::NativeBrowser, tab: &TabId) -> String {
        server_native
            .visual_layout(tab, 60, 10)
            .expect("layout")
            .runs
            .iter()
            .map(|run| run.text.clone())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Tabs linked by `window.open`: messages both ways through the daemon, a named
    /// target reusing its tab, and closing one tab setting `closed` in the other.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn linked_tabs_message_through_the_daemon() {
        let (server, dir) = native_server(
            "windows",
            "<p id=out>none</p><p id=closed>open</p><script>\
             const out = document.getElementById('out');\
             addEventListener('message', (e) => { out.textContent = 'got ' + e.data; });\
             window.popup = window.open('popup.html', 'pop');\
             popup.postMessage('hello', '*');\
             setInterval(() => { document.getElementById('closed').textContent = popup.closed ? 'closed' : 'open'; }, 5);\
             </script>",
            true,
        )
        .await;
        std::fs::write(
            dir.join("popup.html"),
            "<p id=in>waiting</p><script>\
             addEventListener('message', (e) => {\
               document.getElementById('in').textContent = 'popup got ' + e.data;\
               e.source.postMessage('reply to ' + e.data, '*');\
             });</script>",
        )
        .unwrap();
        let opener = TabId::new("tab-0");
        // The harness opened tab-0 without allocating its id.
        server.state.lock().await.next_tab_id = 1;
        let viewport = ViewportHint::from_terminal_cells(60, 10);
        let _ = server
            .handle_request(Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
                images: None,
            })
            .await;
        // The opener's load-time requests (open, then post) wait for its next visual request.
        let _ = server.tick_tab(&opener).await;
        let _ = server
            .handle_request(Request::VisualInput {
                events: Vec::new(),
                viewport,
                base: None,
                find: None,
                images: None,
            })
            .await;
        let native = server.native_browser().await.expect("native");
        let popup = server
            .state
            .lock()
            .await
            .window_names
            .get("pop")
            .cloned()
            .expect("the popup tab is named");
        assert!(page_text(&native, &popup).contains("popup got hello"));
        assert!(page_text(&native, &opener).contains("got reply to hello"));
        // A named target reuses its tab.
        let tabs = server.state.lock().await.tabs.len();
        let _ = server
            .open_window(
                &opener,
                path_to_file_url(&dir.join("next.html")),
                "pop".into(),
                false,
                0,
            )
            .await;
        assert_eq!(server.state.lock().await.tabs.len(), tabs);
        assert!(page_text(&native, &popup).contains("Second"));
        // Closing the popup's tab closes its window in the opener.
        let _ = server.handle_close_tab(popup).await;
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = server.tick_tab(&opener).await;
        assert!(page_text(&native, &opener).contains("closed"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn print_lays_the_active_native_tab_out_on_pages() {
        let (server, dir) = native_server(
            "visual-print",
            "<title>Print</title><style>@page { size: 320px 160px; margin: 0 }\
             @media print { .screen { display: none } } body { margin: 0 } div { height: 96px }\
             </style><div class=screen>Screen</div><div>One</div><div>Two</div>",
            false,
        )
        .await;
        let response = server
            .handle_request(Request::Print {
                tab_id: None,
                settings: trowser_ipc::PrintSettings {
                    raster_percent: Some(50),
                    ..trowser_ipc::PrintSettings::a4(8, 16)
                },
            })
            .await;
        let Response::Printed { pages } = response else {
            panic!("expected printed pages, got {response:?}");
        };
        assert_eq!(pages.len(), 2);
        let text = |page: &trowser_ipc::PrintedPage| {
            page.snapshot
                .runs
                .iter()
                .map(|run| run.text.trim().to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(text(&pages[0]), "One");
        assert_eq!(text(&pages[1]), "Two");
        assert_eq!(pages[1].size, (320.0, 160.0));
        let raster = pages[0].raster.as_ref().expect("pixels");
        assert_eq!((raster.size.width, raster.size.height), (160, 80));
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn find_scrolls_a_pane_to_a_hidden_match() {
        let lines = "<p>Pane line.</p>".repeat(30);
        let (server, dir) = native_server(
            "visual-find-pane",
            &format!(
                "<title>Docs</title><h1>Docs</h1>\
                 <div style=\"overflow:auto; height:5em\">{lines}<p>The buried needle.</p></div>"
            ),
            false,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: Some("needle".to_string()),
                images: None,
            },
        )
        .await;
        assert_eq!(first.matches.len(), 1, "{:?}", first.matches);
        let found = first.matches[0].clone();
        assert!(found.hidden, "the pane clips the match");

        let revealed = visual(
            &server,
            Request::VisualRevealMatch {
                viewport,
                base: Some(first.frame.generation),
                find: "needle".to_string(),
                context: found.context,
                source: found.source.clone(),
                images: None,
            },
        )
        .await;
        let rect = revealed.reveal.expect("the match's cells");
        assert_eq!(revealed.matches.len(), 1);
        assert!(!revealed.matches[0].hidden, "{:?}", revealed.matches);
        assert_eq!(revealed.matches[0].row(), rect.row);
        let snapshot = revealed
            .frame
            .apply(Some(&first.frame.apply(None).unwrap()))
            .unwrap();
        assert!(
            snapshot.runs.iter().any(|run| run.text.contains("needle")),
            "the pane shows the match"
        );
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn frames_list_the_root_rows_around_the_view() {
        let lines = (0..400).fold(String::new(), |mut lines, i| {
            let _ = std::fmt::Write::write_fmt(&mut lines, format_args!("<p>Line {i}</p>"));
            lines
        });
        let (server, dir) = native_server("visual-window", &lines, false).await;
        let at = |scroll_row| ViewportHint {
            scroll_row,
            ..ViewportHint::from_terminal_cells(60, 20)
        };
        let request = |scroll_row| Request::VisualSnapshot {
            viewport: at(scroll_row),
            base: None,
            find: None,
            images: None,
        };
        let whole = visual(&server, request(None))
            .await
            .frame
            .apply(None)
            .unwrap();
        let top = visual(&server, request(Some(0))).await;
        let snapshot = top.frame.apply(None).unwrap();
        let listed = snapshot.root_rows.clone().expect("a window");
        assert!(listed.end < whole.rows, "{listed:?} of {}", whole.rows);
        assert!(snapshot.runs.len() < whole.runs.len());
        // Lower down: the rows around the view, as the whole frame has them.
        let low = visual(&server, request(Some(300)))
            .await
            .frame
            .apply(None)
            .unwrap();
        let rows = |snapshot: &trowser_ipc::layout::LayoutSnapshot| -> Vec<String> {
            snapshot
                .runs
                .iter()
                .filter(|run| (300..320).contains(&run.origin.row))
                .map(|run| run.text.clone())
                .collect()
        };
        assert_eq!(rows(&low), rows(&whole));
        assert_ne!(rows(&low).len(), 0);
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tab_and_fragments_reach_into_scroll_panes() {
        let lines = "<p>Pane line.</p>".repeat(30);
        let (server, dir) = native_server(
            "visual-focus-pane",
            &format!(
                "<title>Docs</title><p><a href=\"#buried\">To the end</a></p>\
                 <div style=\"overflow:auto; height:5em\">{lines}\
                 <h2 id=\"buried\">Buried</h2><button>Deep button</button></div>"
            ),
            false,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
                images: None,
            },
        )
        .await;
        let snapshot = first.frame.apply(None).unwrap();
        // The frame lists only what the pane shows: not the button.
        assert!(
            snapshot
                .focusables
                .iter()
                .all(|target| target.role != FocusRole::Button),
            "{:?}",
            snapshot.focusables
        );
        assert!(
            snapshot
                .anchors
                .iter()
                .all(|anchor| &*anchor.name != "buried")
        );
        // Tab moves past the link into the pane: the document scrolls it there.
        let mut base = (first.frame.generation, snapshot);
        let mut steps = Vec::new();
        for _ in 0..2 {
            let update = visual(
                &server,
                Request::VisualInput {
                    events: vec![InputEvent::FocusStep { backwards: false }],
                    viewport,
                    base: Some(base.0),
                    find: None,
                    images: None,
                },
            )
            .await;
            let snapshot = update.frame.apply(Some(&base.1)).unwrap();
            steps.push((update.focus, update.reveal, snapshot.clone()));
            base = (update.frame.generation, snapshot);
        }
        let (focus, reveal, snapshot) = &steps[1];
        let button = snapshot
            .focusables
            .iter()
            .find(|target| target.role == FocusRole::Button)
            .expect("the pane shows the button");
        assert_eq!(*focus, Some(button.node));
        assert!(reveal.is_some());
        // A link to a fragment in the pane scrolls the pane to it.
        let link = steps[0].2.links[0].rects[0];
        let clicked = visual(
            &server,
            Request::VisualInput {
                events: vec![InputEvent::Click {
                    point: CellPoint::new(link.col, link.row),
                }],
                viewport,
                base: Some(base.0),
                find: None,
                images: None,
            },
        )
        .await;
        let rect = clicked.reveal.expect("the heading's cells");
        let snapshot = clicked.frame.apply(Some(&base.1)).unwrap();
        let anchor = snapshot
            .anchors
            .iter()
            .find(|anchor| &*anchor.name == "buried")
            .expect("the pane shows the heading");
        assert_eq!(anchor.rect.row, rect.row);
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn post_forms_navigate_the_tab() {
        let (server, dir) = native_server(
            "visual-post",
            "<title>Index</title><form method=post action=next.html>\
             <input name=q value=x><button>Send</button></form>",
            false,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
                images: None,
            },
        )
        .await;
        let snapshot = first.frame.apply(None).expect("whole frame");
        let button = snapshot
            .focusables
            .iter()
            .find(|target| target.role == FocusRole::Button)
            .expect("button")
            .node;
        let submitted = visual(
            &server,
            Request::VisualInput {
                events: vec![InputEvent::Activate { node: button }],
                viewport,
                base: Some(first.frame.generation),
                find: None,
                images: None,
            },
        )
        .await;
        assert_eq!(submitted.notice, None);
        assert!(submitted.navigated);
        assert_eq!(submitted.title, "Next");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn frames_carry_the_engines_find_matches() {
        let (server, dir) = native_server(
            "visual-find",
            "<title>Find</title><h1>Searching</h1><p>One needle here.</p>\
             <p>Two NEEDLE words: needle.</p>",
            false,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let found = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: Some("needle".to_string()),
                images: None,
            },
        )
        .await;
        let snapshot = found.frame.apply(None).expect("whole frame");
        assert_eq!(found.matches.len(), 3, "{:?}", found.matches);
        for found in &found.matches {
            let rect = found.rects[0];
            let run = snapshot
                .runs
                .iter()
                .find(|run| {
                    run.origin.row == rect.row && run.text.to_lowercase().contains("needle")
                })
                .expect("a run on the match's row");
            let start = usize::try_from(rect.col - run.origin.col).unwrap();
            assert!(
                run.text[start..].to_lowercase().starts_with("needle"),
                "{:?} at {rect:?}",
                run.text
            );
        }
        let without = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: Some(found.frame.generation),
                find: None,
                images: None,
            },
        )
        .await;
        assert_eq!(without.matches, Vec::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The focused visual tab's timers run in the daemon between requests:
    /// a timer navigation is noticed without one and carried out at the
    /// next frame.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn the_daemon_ticks_the_focused_visual_tab() {
        let (server, dir) = native_server(
            "visual-ticker",
            "<title>Index</title><p id=c>waiting</p><script>\
             setTimeout(() => { location.href = 'next.html'; }, 300);\
             </script>",
            true,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
                images: None,
            },
        )
        .await;
        assert_eq!(first.title, "Index");
        let wake = first.wake_ms.expect("a timer is scheduled");
        assert!((100..=1000).contains(&wake), "{wake}");
        let tab = TabId::new("tab-0");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !server.state.lock().await.visual_pending.contains_key(&tab) {
            assert!(
                std::time::Instant::now() < deadline,
                "the ticker never ran the timer"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let next = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: Some(first.frame.generation),
                find: None,
                images: None,
            },
        )
        .await;
        assert!(next.navigated);
        assert_eq!(next.title, "Next");
        assert_eq!(next.wake_ms, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The next request at `listener`, its head read and the head of its answer sent.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    async fn answer(listener: &tokio::net::TcpListener, headers: &str) -> tokio::net::TcpStream {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let answer =
            format!("HTTP/1.1 200 OK\r\naccess-control-allow-origin: *\r\n{headers}\r\n\r\n");
        stream.write_all(answer.as_bytes()).await.unwrap();
        stream
    }

    /// Whether the other side closes `stream` soon.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    async fn closes(stream: &mut tokio::net::TcpStream) -> bool {
        use tokio::io::AsyncReadExt as _;

        let read = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read_u8());
        read.await.is_ok_and(|byte| byte.is_err())
    }

    /// The event stream of a page ends with its document, however that goes, and a tab without
    /// one does not connect again.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn event_streams_end_with_their_document() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt as _;

        const HEAD: &str = "content-type: text/event-stream";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut config = TrowserConfig::default();
        config.browser.native_scripts = true;
        config.resources.max_awake_tabs = Some(1);
        let (server, dir) = native_server_with(
            "visual-events",
            &format!(
                "<p id=c>waiting</p><script>\
                 new EventSource('http://{address}/').onmessage = (e) => {{\
                   document.getElementById('c').textContent = e.data;\
                 }};</script>"
            ),
            config,
        )
        .await;
        let tab = TabId::new("tab-0");
        let native = server.native_browser().await.unwrap();
        let show = async || {
            let request = Request::VisualSnapshot {
                viewport: ViewportHint::from_terminal_cells(60, 20),
                base: None,
                find: None,
                images: None,
            };
            visual(&server, request).await;
        };
        let nobody_comes = async || {
            let wait = tokio::time::timeout(Duration::from_millis(1500), listener.accept());
            assert!(wait.await.is_err(), "the page connected again");
        };

        // (The page starts its script with its first layout.)
        show().await;
        let mut events = answer(&listener, HEAD).await;
        events.write_all(b"retry: 0\ndata: news\n\n").await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !page_text(&native, &tab).contains("news") {
            assert!(std::time::Instant::now() < deadline, "no news");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Another document takes its place.
        let url = path_to_file_url(&dir.join("index.html"));
        server.reload_page(&tab, &url, None).await.expect("reload");
        assert!(closes(&mut events).await);
        show().await;
        let mut events = answer(&listener, HEAD).await;

        // The page connects again after the server ended it.
        events.write_all(b"retry: 0\ndata: a\n\n").await.unwrap();
        drop(events);
        let mut events = answer(&listener, HEAD).await;
        events.write_all(b"retry: 0\ndata: b\n\n").await.unwrap();

        // Another tab is shown, and this one has to sleep: once with its stream, once while it
        // waits to connect again.
        let next = path_to_file_url(&dir.join("next.html"));
        for is_waiting in [false, true] {
            let other = TabId::new("tab-1");
            let page = server
                .open_engine_tab(TabEngine::Native, other.clone(), &next, None)
                .await
                .expect("open");
            if is_waiting {
                events.shutdown().await.unwrap();
                // (It connects again after half a second.)
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            server
                .store_page_state_with(other.clone(), page, Some(TabEngine::Native))
                .await;
            server.sleep_excess_tabs().await;
            let lifecycle = server.state.lock().await.tabs[&tab].lifecycle;
            assert!(lifecycle.is_sleeping());
            if !is_waiting {
                assert!(closes(&mut events).await);
            }
            nobody_comes().await;

            // It has its stream again when it wakes.
            server.close_engine_tabs(std::slice::from_ref(&other)).await;
            let page = server.reload_page(&tab, &url, None).await.expect("wake");
            server.store_page_state(tab.clone(), page).await;
            server.state.lock().await.active_tab = Some(tab.clone());
            show().await;
            events = answer(&listener, HEAD).await;
            events.write_all(b"retry: 0\ndata: c\n\n").await.unwrap();
        }

        // The tab is closed.
        server.close_engine_tabs(std::slice::from_ref(&tab)).await;
        assert!(closes(&mut events).await);
        nobody_comes().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What a page reads from a response that has no end shows without input or timers, and
    /// nobody waits for the end.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn a_response_shows_while_it_comes() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (server, dir) = native_server(
            "visual-stream",
            &format!(
                "<title>Chat</title><p id=c>waiting</p><script>\
                 fetch('http://{address}/chat').then(async (response) => {{\
                   const reader = response.body.getReader();\
                   for (;;) {{\
                     const {{ value }} = await reader.read();\
                     document.getElementById('c').textContent += new TextDecoder().decode(value);\
                   }}\
                 }});</script>"
            ),
            true,
        )
        .await;
        let request = Request::VisualSnapshot {
            viewport: ViewportHint::from_terminal_cells(60, 20),
            base: None,
            find: None,
            images: None,
        };
        let first = visual(&server, request.clone()).await;
        assert!(first.wake_ms.is_some_and(|wake| wake <= 250), "{first:?}");
        let mut chat = answer(&listener, "transfer-encoding: chunked").await;

        // Only the daemon's ticker is there to look at the page now.
        let native = server.native_browser().await.unwrap();
        let tab = TabId::new("tab-0");
        for (piece, shown) in [
            ("4\r\n one\r\n", "waiting one"),
            ("4\r\n two\r\n", "one two"),
        ] {
            chat.write_all(piece.as_bytes()).await.unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            while !page_text(&native, &tab).contains(shown) {
                assert!(std::time::Instant::now() < deadline, "{shown} never showed");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        let later = visual(&server, request).await;
        assert!(later.wake_ms.is_some_and(|wake| wake <= 250), "{later:?}");

        let settled = server
            .handle_request(Request::Settle {
                tab_id: Some(tab),
                max_wait_ms: 5000,
            })
            .await;
        assert!(
            matches!(
                settled,
                Response::Settled {
                    state: SettleState::Settled,
                    waited_ms: ..1000,
                }
            ),
            "{settled:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A client that waits hears of a change at once and of nothing else: neither of time that
    /// passes nor of the frames another client takes.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn clients_wait_for_news() {
        use std::time::{Duration, Instant};
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (server, dir) = native_server(
            "visual-wait",
            &format!(
                "<title>Chat</title><input id=i><p id=c>waiting</p><script>\
                 fetch('http://{address}/chat').then(async (response) => {{\
                   const {{ value }} = await response.body.getReader().read();\
                   document.getElementById('c').textContent = new TextDecoder().decode(value);\
                   setTimeout(() => {{ document.title = 'Later'; }}, 700);\
                 }});</script>"
            ),
            true,
        )
        .await;
        let take = async || {
            let request = Request::VisualSnapshot {
                viewport: ViewportHint::from_terminal_cells(60, 20),
                base: None,
                find: None,
                images: None,
            };
            visual(&server, request).await
        };
        let wait = |frame: u64, max_wait_ms: u32| {
            let server = server.clone();
            tokio::spawn(async move {
                let start = Instant::now();
                let request = Request::VisualWait {
                    tab_id: TabId::new("tab-0"),
                    frame,
                    max_wait_ms,
                };
                assert_eq!(server.handle_request(request).await, Response::Ok);
                start.elapsed()
            })
        };

        // (The page starts its script with its first layout.)
        take().await;
        let mut chat = answer(&listener, "transfer-encoding: chunked").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let first = take().await.frame.generation;
        let waits = wait(first, 20_000);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let second = take().await;
        assert!(second.wake_ms.is_some_and(|wake| wake <= 250), "{second:?}");
        assert!(wait(second.frame.generation, 600).await.unwrap() >= Duration::from_millis(600));
        assert!(!waits.is_finished());

        // A change ends every wait, those for outdated frames that begin later too.
        chat.write_all(b"4\r\nnews\r\n").await.unwrap();
        assert!(waits.await.unwrap() < Duration::from_secs(5));
        assert!(wait(second.frame.generation, 20_000).await.unwrap() < Duration::from_secs(1));
        let frame = take().await;
        assert!(format!("{frame:?}").contains("news"), "{frame:?}");

        // A timer that is due ends one, too.
        let timed = wait(frame.frame.generation, 20_000).await.unwrap();
        assert!(timed < Duration::from_secs(3), "{timed:?}");

        // So does a tab that goes away; and a frame of another daemon is worth nothing.
        let mut last = take().await.frame.generation;
        while wait(last, 400).await.unwrap() < Duration::from_millis(400) {
            last = take().await.frame.generation;
        }
        let waits = wait(last, 20_000);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waits.is_finished());
        assert!(wait(last + 50, 20_000).await.unwrap() < Duration::from_secs(1));
        server.close_native_document(&TabId::new("tab-0")).await;
        assert!(waits.await.unwrap() < Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Input of one client is news for all that wait.
    #[tokio::test]
    async fn input_is_news_for_other_clients() {
        use std::time::{Duration, Instant};

        let (server, dir) = native_server("visual-wait-input", "<input><p>x</p>", false).await;
        let request = Request::VisualSnapshot {
            viewport: ViewportHint::from_terminal_cells(60, 20),
            base: None,
            find: None,
            images: None,
        };
        let frame = visual(&server, request).await.frame.generation;
        let waits: Vec<_> = (0..3)
            .map(|_| {
                let server = server.clone();
                tokio::spawn(async move {
                    let tab = TabId::new("tab-0");
                    let limit = Duration::from_secs(20);
                    server.handle_visual_wait(&tab, frame, limit).await
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(waits.iter().all(|wait| !wait.is_finished()));
        let typed = [
            InputEvent::FocusStep { backwards: false },
            InputEvent::Text {
                text: "abc".to_string(),
            },
        ];
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        // The clients that wait do not hold the input up.
        let start = Instant::now();
        let shown = visual(&server, frame_request(&typed, viewport, frame)).await;
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(format!("{shown:?}").contains("abc"), "{shown:?}");
        for wait in waits {
            tokio::time::timeout(Duration::from_secs(2), wait)
                .await
                .expect("the wait ends")
                .unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A client that closes its connection waits no longer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wait_ends_with_its_connection() {
        use std::time::Duration;

        let (server, dir) = native_server("visual-wait-closed", "<p>x</p>", false).await;
        let request = Request::VisualSnapshot {
            viewport: ViewportHint::from_terminal_cells(60, 20),
            base: None,
            find: None,
            images: None,
        };
        let frame = visual(&server, request).await.frame.generation;
        let (mut client, daemon) = tokio::net::UnixStream::pair().unwrap();
        let request = Request::VisualWait {
            tab_id: TabId::new("tab-0"),
            frame,
            max_wait_ms: 20_000,
        };
        crate::write_message(&mut client, &request).await.unwrap();
        let answering = tokio::spawn(async move { server.handle_stream(daemon).await.is_ok() });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!answering.is_finished());
        drop(client);
        let ended = tokio::time::timeout(Duration::from_secs(2), answering).await;
        assert!(ended.expect("the wait ends").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What the page logged, each with where it comes from.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    async fn said(server: &TrowserServer) -> Vec<(String, String)> {
        let request = Request::Console {
            tab_id: Some(TabId::new("tab-0")),
            after: None,
            limit: 100,
        };
        let Response::Console { part, .. } = server.handle_request(request).await else {
            panic!("no console");
        };
        part.entries
            .into_iter()
            .filter(|entry| entry.kind == trowser_browser::ConsoleKind::Message)
            .map(|entry| (entry.text, entry.source.unwrap_or_default()))
            .collect()
    }

    /// A page is there before its scripts are, which then run though nobody looks at it, and
    /// settling waits for them longer than a page may take for work of its own.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn a_page_opens_before_its_scripts_come() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (server, dir) = native_server(
            "early",
            &format!(
                "<p id=a>first</p><script src='http://{address}/slow.js'></script><p>last</p>\n\
                 <script>console.warn('inline')</script>"
            ),
            true,
        )
        .await;
        let tab = TabId::new("tab-0");
        let native = server.native_browser().await.unwrap();
        let text = page_text(&native, &tab);
        assert!(text.contains("first") && !text.contains("last"), "{text}");
        assert_eq!(
            native.network_wait(&tab).unwrap(),
            trowser_browser_native::NetworkWait::Document
        );
        assert_eq!(said(&server).await.len(), 0);
        let script = "document.getElementById('a').textContent = 'changed';\nconsole.log('late');";
        let settling = server.handle_request(Request::Settle {
            tab_id: Some(tab.clone()),
            max_wait_ms: 100,
        });
        let answering = async {
            let head = format!(
                "content-type: text/javascript\r\ncontent-length: {}",
                script.len()
            );
            let mut slow = answer(&listener, &head).await;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            slow.write_all(script.as_bytes()).await.unwrap();
            slow
        };
        let (settled, _slow) = tokio::join!(settling, answering);
        assert!(
            matches!(
                settled,
                Response::Settled {
                    state: SettleState::Settled,
                    waited_ms: 400..,
                }
            ),
            "{settled:?}"
        );
        let text = page_text(&native, &tab);
        assert!(text.contains("changed last"), "{text}");
        // What was logged after the page was shown is there, too, with where it comes from.
        let said = said(&server).await;
        assert_eq!(said.len(), 2, "{said:?}");
        assert_eq!((&*said[0].0, &*said[1].0), ("late", "inline"));
        // (QuickJS does not tell.)
        if cfg!(feature = "native-scripts") {
            assert_eq!(said[0].1, format!("http://{address}/slow.js:2"));
            assert!(said[1].1.ends_with("index.html:2"), "{said:?}");
        }
        assert!(server.state.lock().await.finishing.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A page that waits for a response settles once that has come and is shown, though it took
    /// longer than the page may take for work of its own.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn settling_waits_for_responses() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (server, dir) = native_server(
            "settle-response",
            &format!(
                "<title>Late</title><p id=c>waiting</p><script>\
                 fetch('http://{address}/slow').then((response) => response.text())\
                   .then((text) => {{ document.getElementById('c').textContent = text; }});\
                 </script>"
            ),
            true,
        )
        .await;
        let tab = TabId::new("tab-0");
        let settling = server.handle_request(Request::Settle {
            tab_id: Some(tab.clone()),
            max_wait_ms: 300,
        });
        let answering = async {
            let mut slow = answer(&listener, "content-length: 7").await;
            slow.write_all(b"arri").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            slow.write_all(b"ved").await.unwrap();
            slow
        };
        let (settled, _slow) = tokio::join!(settling, answering);
        assert!(
            matches!(
                settled,
                Response::Settled {
                    state: SettleState::Settled,
                    waited_ms: 600..,
                }
            ),
            "{settled:?}"
        );
        let native = server.native_browser().await.unwrap();
        assert!(page_text(&native, &tab).contains("arrived"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Going back and loading a page again show it where it was left.
    #[tokio::test]
    async fn pages_see_the_view_scroll_and_can_scroll_it() {
        let body = format!(
            "<p id=at>none</p>{}<p id=low>low</p>{}<script>
            const at = document.getElementById('at');
            let seen = false;
            const tell = () => {{ at.textContent = `at ${{scrollY > 0}} ${{seen}}`; }};
            addEventListener('scroll', tell);
            new IntersectionObserver(([entry]) => {{ seen = entry.isIntersecting; tell(); }})
                .observe(document.getElementById('low'));
            addEventListener('click', () => scrollTo(0, 0));</script>",
            "<p>A paragraph.</p>".repeat(100),
            "<p>A paragraph.</p>".repeat(100),
        );
        let (server, dir) = native_server("view-scroll", &body, true).await;
        let at = |row| ViewportHint {
            scroll_row: Some(row),
            ..ViewportHint::from_terminal_cells(60, 10)
        };
        let show = async |row, text: &'static str| {
            for _ in 0..200 {
                let request = Request::VisualSnapshot {
                    viewport: at(row),
                    base: None,
                    find: None,
                    images: None,
                };
                visual(&server, request).await;
                let whole = server.native_browser().await.unwrap();
                let tab = server.state.lock().await.active_tab.clone().unwrap();
                let found = crate::run_blocking(move || whole.find(&tab, text))
                    .await
                    .unwrap();
                if !found.is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("no {text} at {row}");
        };
        show(0, "at false false").await;
        show(30, "at true false").await;
        let low = {
            let native = server.native_browser().await.unwrap();
            let tab = server.state.lock().await.active_tab.clone().unwrap();
            let found = crate::run_blocking(move || native.scroll_to_anchor(&tab, "low"));
            found.await.unwrap().expect("the element").row
        };
        show(low - 5, "at true true").await;
        let click = Request::VisualInput {
            viewport: at(low - 5),
            events: vec![InputEvent::Click {
                point: CellPoint::new(1, low),
            }],
            base: None,
            find: None,
            images: None,
        };
        let update = visual(&server, click).await;
        assert_eq!(update.reveal.map(|rect| rect.row), Some(0));
        show(0, "at false false").await;
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_page_is_shown_where_it_was_left() {
        for kept_pages in [4, 0] {
            let mut config = TrowserConfig::default();
            config.resources.kept_pages = kept_pages;
            let long = "<p>A paragraph.</p>".repeat(200);
            let name = format!("left-at-{kept_pages}");
            let (server, dir) = native_server_with(&name, &long, config).await;
            let at = |scroll_row| ViewportHint {
                scroll_row,
                ..ViewportHint::from_terminal_cells(60, 10)
            };
            let show = |scroll_row| Request::VisualSnapshot {
                viewport: at(scroll_row),
                base: None,
                find: None,
                images: None,
            };
            let frame = visual(&server, show(None)).await;
            assert_eq!(frame.reveal, None);
            let go = async |request| {
                let response = server.handle_request(request).await;
                assert!(matches!(response, Response::Opened { .. }), "{response:?}");
                let frame = visual(&server, show(None)).await;
                // (It is said once.)
                let again = visual(&server, show(Some(0))).await;
                assert_eq!(again.reveal, None);
                frame.reveal.map(|rect| (rect.row, rect.height > 10))
            };
            let reload = Request::Reload {
                viewport: Some(at(Some(30))),
            };
            assert_eq!(go(reload).await, Some((30, true)), "{kept_pages}");
            let next = Request::NavigateActive {
                url: path_to_file_url(&dir.join("next.html")),
                viewport: Some(at(Some(50))),
            };
            assert_eq!(go(next).await, None, "{kept_pages}");
            let back = Request::Back {
                viewport: Some(at(Some(0))),
            };
            assert_eq!(go(back).await, Some((50, true)), "{kept_pages}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A background tab stuck in a long script turn delays neither switching to another
    /// tab nor telling that tab it shows.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn a_busy_background_tab_does_not_hold_up_a_tab_switch() {
        use std::time::{Duration, Instant};

        const SPIN: Duration = Duration::from_secs(6);

        let (server, dir) = native_server("busy-background", "<title>Shown</title>", true).await;
        std::fs::write(
            dir.join("quiet.html"),
            "<p id=out>loaded</p><script>addEventListener('visibilitychange', () => {\
             document.getElementById('out').textContent = 'now ' + document.visibilityState; });\
             </script>",
        )
        .unwrap();
        std::fs::write(
            dir.join("busy.html"),
            format!(
                "<p>busy</p><script>addEventListener('visibilitychange', () => {{\
                 const end = Date.now() + {}; while (Date.now() < end) {{}} }});</script>",
                SPIN.as_millis()
            ),
        )
        .unwrap();
        let quiet = TabId::new("tab-1");
        let busy = TabId::new("tab-2");
        for (tab, page) in [(&quiet, "quiet.html"), (&busy, "busy.html")] {
            let url = path_to_file_url(&dir.join(page));
            let page = server
                .open_engine_tab(TabEngine::Native, tab.clone(), &url, None)
                .await
                .expect("open");
            server
                .store_page_state_with(tab.clone(), page, Some(TabEngine::Native))
                .await;
        }
        let show = || {
            visual(
                &server,
                Request::VisualSnapshot {
                    viewport: ViewportHint::from_terminal_cells(60, 10),
                    base: None,
                    find: None,
                    images: None,
                },
            )
        };
        let native = server.native_browser().await.expect("native");
        // Show the first tab until the busy one, in the background, is in its long turn: its
        // document answers nothing.
        server.state.lock().await.active_tab = Some(TabId::new("tab-0"));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let _ = show().await;
            let (native, busy) = (std::sync::Arc::clone(&native), busy.clone());
            let layout = tokio::task::spawn_blocking(move || page_text(&native, &busy));
            if tokio::time::timeout(Duration::from_millis(500), layout)
                .await
                .is_err()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the busy tab was never told it is hidden"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(page_text(&native, &quiet).contains("now hidden"));

        let switched = Instant::now();
        let _ = server
            .handle_request(Request::SwitchTab {
                tab_id: quiet.clone(),
            })
            .await;
        let _ = show().await;
        let framed = switched.elapsed();
        while !page_text(&native, &quiet).contains("now visible") {
            assert!(
                switched.elapsed() < SPIN,
                "the shown tab still counts as hidden"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let shown = switched.elapsed();
        println!("switched: first frame {framed:?}, visible {shown:?}");
        assert!(framed < Duration::from_secs(2), "{framed:?}");
        assert!(shown < SPIN / 2, "{shown:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Background tabs are not ticked.
    #[tokio::test]
    async fn only_the_active_leased_tab_ticks() {
        let (server, dir) = native_server("visual-lease", "<title>Index</title>", false).await;
        let tab = TabId::new("tab-0");
        assert_eq!(server.ticking_tab().await, None);
        server.renew_tick_lease(&tab).await;
        server.state.lock().await.active_tab = Some(tab.clone());
        assert_eq!(
            server.ticking_tab().await.map(|(tab, _)| tab),
            Some(tab.clone())
        );
        server.state.lock().await.active_tab = Some(TabId::new("tab-1"));
        assert_eq!(server.ticking_tab().await, None);
        server.state.lock().await.active_tab = Some(tab.clone());
        server
            .state
            .lock()
            .await
            .visual_focus
            .as_mut()
            .unwrap()
            .lease_until = std::time::Instant::now();
        assert_eq!(server.ticking_tab().await, None);
        assert!(server.state.lock().await.visual_focus.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A 1x1 red PNG. (A data URL: `bmux_html` loads a `file:` page's
    /// relative subresources only under its base URL string.)
    const RED_PNG: &str = "data:image/png;base64,\
        iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";

    /// Island pixels travel once: a client holding their hash gets the hash
    /// alone.
    #[tokio::test]
    async fn island_pixels_are_sent_once_by_content_hash() {
        let (server, dir) = native_server(
            "visual-islands",
            &format!(
                "<title>Islands</title><p>A picture:</p>\
                 <img src=\"{RED_PNG}\" width=36 height=36 alt=\"Red square\">"
            ),
            false,
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let request = |base, images| Request::VisualSnapshot {
            viewport,
            base,
            find: None,
            images,
        };
        let first = visual(&server, request(None, None)).await;
        assert_eq!(first.rasters, Vec::new(), "no pixels unless asked");
        let snapshot = first.frame.apply(None).expect("whole frame");
        let island = snapshot.islands.first().expect("an image island");
        assert_eq!(island.alt.as_deref(), Some("Red square"));
        let want = trowser_ipc::VisualImages {
            want: vec![island.id],
            held: Vec::new(),
        };
        let drawn = visual(
            &server,
            request(Some(first.frame.generation), Some(want.clone())),
        )
        .await;
        assert_eq!(drawn.rasters.len(), 1, "{:?}", drawn.rasters);
        let raster = &drawn.rasters[0];
        assert_eq!(raster.island, island.id);
        let pixels = raster.pixels.as_ref().expect("pixels the first time");
        assert_eq!(&pixels.rgba[..4], &[255, 0, 0, 255]);
        let held = visual(
            &server,
            request(
                Some(drawn.frame.generation),
                Some(trowser_ipc::VisualImages {
                    held: vec![raster.hash],
                    ..want
                }),
            ),
        )
        .await;
        assert_eq!(held.rasters.len(), 1);
        assert_eq!(held.rasters[0].hash, raster.hash);
        assert_eq!(held.rasters[0].pixels, None, "held pixels are not resent");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A native page whose script fetches data when it loads, through the
    /// daemon in visual mode: the navigation and the script's fetch both go through the
    /// native network stack, and the document's cookie reaches the fetch.
    #[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
    #[tokio::test]
    async fn native_page_fetches_data_on_load() {
        use std::io::{BufRead as _, BufReader, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let mut cookie = String::new();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("cookie")
                    {
                        cookie = value.trim().to_string();
                    }
                }
                let (content_type, extra, body) = if line.contains("/data.json") {
                    (
                        "application/json",
                        String::new(),
                        format!("{{\"items\":[\"alpha\",\"beta\"],\"cookie\":\"{cookie}\"}}"),
                    )
                } else {
                    (
                        "text/html; charset=utf-8",
                        "set-cookie: visit=1; Path=/\r\n".to_string(),
                        "<title>App</title><main><h1>App</h1><ul id=list></ul></main><script>\
                         fetch('/data.json').then((r) => r.json()).then((data) => {\
                           for (const item of data.items.concat([data.cookie])) {\
                             const li = document.createElement('li');\
                             li.textContent = 'Item ' + item;\
                             document.getElementById('list').appendChild(li);\
                           }\
                         });</script>"
                            .to_string(),
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: {content_type}\r\n\
                     {extra}content-length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let mut config = TrowserConfig::default();
        config.browser.backend = BackendSelection::Native;
        config.browser.profile = "temporary".to_string();
        let server = TrowserServer::new(ConfigPaths::resolve(), config);
        let tab = TabId::new("tab-0");
        let page = server
            .open_engine_tab(
                TabEngine::Native,
                tab.clone(),
                &format!("{base}/app.html"),
                None,
            )
            .await
            .expect("open native tab");
        assert_eq!(page.title, "App");
        server
            .store_page_state_with(tab, page, Some(TabEngine::Native))
            .await;
        // The page shows before its data does. Frames are asked for as clients do until then.
        let mut asked = 0;
        let text = loop {
            let request = Request::VisualSnapshot {
                viewport: ViewportHint::from_terminal_cells(60, 20),
                base: None,
                find: None,
                images: None,
            };
            let update = visual(&server, request).await;
            asked += 1;
            let frame = update.frame.apply(None).expect("whole frame");
            let runs = frame.runs.iter().map(|run| run.text.as_str());
            let text = runs.collect::<Vec<_>>().join(" ");
            if text.contains("Item alpha") {
                break text;
            }
            let wake = update.wake_ms.expect("the page waits for its data");
            assert!(asked < 100, "{text}");
            tokio::time::sleep(std::time::Duration::from_millis(wake.into())).await;
        };
        assert!(text.contains("Item beta"), "{text}");
        assert!(text.contains("Item visit=1"), "{text}");
    }

    /// The bmux.dev docs layout (a full-height flex column with a scrolling sidebar and
    /// content column) with `sections` content sections (about 13 elements each).
    fn synthetic_docs(sections: usize) -> String {
        use std::fmt::Write as _;
        let mut html = String::from(
            "<!DOCTYPE html><html style=\"height:100%\"><head><title>Docs</title></head>\
             <body style=\"height:100%;overflow:auto;margin:0\">\
             <div style=\"display:flex;flex-direction:column;overflow-y:auto;width:100%;height:100%\">\
             <header style=\"display:flex;padding:12px;gap:8px\"><a href=\"/\">bmux</a></header>\
             <main style=\"display:flex;min-height:0;flex-grow:1\">\
             <aside style=\"overflow-y:auto;width:200px;min-width:200px\">",
        );
        for index in 0..sections / 4 {
            let _ = write!(
                html,
                "<a href=\"#s{index}\" style=\"display:block;padding:4px\">Page {index}</a>"
            );
        }
        html.push_str(
            "</aside><div style=\"overflow-y:auto;min-height:0;flex-grow:1;padding:24px\">\
             <div id=\"docs-body\">",
        );
        for index in 0..sections {
            let _ = write!(
                html,
                "<h2 id=\"s{index}\">Section {index}</h2>\
                 <div style=\"margin-bottom:16px\">Paragraph {index} with <a href=\"#s{index}\">a \
                 link</a>, <code>inline code</code> and <strong>some strong text</strong> that \
                 wraps over several lines at narrow widths.</div>\
                 <ul><li>One</li><li>Two <em>three</em></li></ul>"
            );
        }
        html.push_str("</div></div></main></div></body></html>");
        html
    }

    /// What the frames of scroll steps, an insert and a relayout cost over IPC: encoded
    /// bytes and daemon time per request, with the band updates they carry, on the bmux.dev
    /// docs page (`TROWSER_BENCH_DOCS`, a path to its HTML) and a synthetic docs page of
    /// about 20 000 elements.
    ///
    /// ```sh
    /// TROWSER_BENCH_DOCS=../bmux/packages/html/tests/fixtures/bmuxdev/docs.html \
    ///   cargo test --release -p trowser_server --features native -- --ignored --nocapture visual_frame_costs
    /// ```
    #[tokio::test]
    #[ignore = "benchmark"]
    async fn visual_frame_costs() {
        // A key appends a paragraph to the content column.
        let script = "<script>document.addEventListener('keydown', () => {\
            const host = document.getElementById('docs-body') || document.querySelector('main') \
            || document.body; const p = document.createElement('p'); \
            p.textContent = 'An inserted paragraph.'; host.appendChild(p); });</script>";
        let mut pages = vec![("synthetic-20k", synthetic_docs(1500))];
        if let Some(docs) = std::env::var_os("TROWSER_BENCH_DOCS") {
            pages.insert(0, ("bmux.dev/docs", std::fs::read_to_string(docs).unwrap()));
        }
        for (name, html) in pages {
            let (server, dir) = native_server(
                &format!("bench-{}", name.len()),
                &format!("{html}{script}"),
                true,
            )
            .await;
            let viewport = ViewportHint::from_terminal_cells(120, 40);
            let first = visual(
                &server,
                Request::VisualSnapshot {
                    viewport,
                    base: None,
                    find: None,
                    images: None,
                },
            )
            .await;
            let mut base = (first.frame.generation, first.frame.apply(None).unwrap());
            println!(
                "{name}: first frame {} bytes, {} bands",
                bmux_codec::to_vec(&first).unwrap().len(),
                first.frame.bands.len()
            );
            let cases: [(&str, Vec<InputEvent>, ViewportHint); 4] = [
                ("scroll line", vec![scroll(1)], viewport),
                ("scroll page", vec![scroll_page()], viewport),
                (
                    "insert",
                    vec![InputEvent::Key {
                        key: "x".to_string(),
                        modifiers: Modifiers::default(),
                    }],
                    viewport,
                ),
                (
                    "relayout",
                    Vec::new(),
                    ViewportHint::from_terminal_cells(100, 40),
                ),
            ];
            for (case, events, at) in cases {
                if std::env::var("TROWSER_BENCH_CASE").is_ok_and(|only| only != case) {
                    continue;
                }
                let mut bytes = Vec::new();
                let mut times = Vec::new();
                let mut kinds = [0_usize; 4];
                let steps = std::env::var("TROWSER_BENCH_STEPS")
                    .ok()
                    .and_then(|steps| steps.parse().ok())
                    .unwrap_or(20);
                for step in 0..steps {
                    // Relayouts alternate between two widths.
                    let at = if step % 2 == 0 { at } else { viewport };
                    let start = std::time::Instant::now();
                    let update = visual(&server, frame_request(&events, at, base.0)).await;
                    times.push(start.elapsed());
                    bytes.push(bmux_codec::to_vec(&update).unwrap().len());
                    for band in &update.frame.bands {
                        kinds[match band {
                            BandUpdate::Keep(_) => 0,
                            BandUpdate::Paint(_) => 1,
                            BandUpdate::Shift { .. } => 2,
                            BandUpdate::Patch(_) => 3,
                        }] += 1;
                    }
                    let snapshot = update.frame.apply(Some(&base.1)).unwrap();
                    base = (update.frame.generation, snapshot);
                }
                times.sort_unstable();
                bytes.sort_unstable();
                println!(
                    "{name:<14} {case:<12} median {:>9.2?} {:>6} bytes (max {:>6}), bands per \
                     frame: keep {} paint {} shift {} patch {}",
                    times[times.len() / 2],
                    bytes[bytes.len() / 2],
                    bytes[bytes.len() - 1],
                    kinds[0] / steps,
                    kinds[1] / steps,
                    kinds[2] / steps,
                    kinds[3] / steps,
                );
            }
            drop(server);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// `events` for the frame based on `base`, or a snapshot at `viewport`
    /// without events.
    fn frame_request(events: &[InputEvent], viewport: ViewportHint, base: u64) -> Request {
        if events.is_empty() {
            Request::VisualSnapshot {
                viewport,
                base: Some(base),
                find: None,
                images: None,
            }
        } else {
            Request::VisualInput {
                events: events.to_vec(),
                viewport,
                base: Some(base),
                find: None,
                images: None,
            }
        }
    }

    /// One line down in the document's main scroller.
    const fn scroll(rows: i32) -> InputEvent {
        InputEvent::Scroll {
            point: None,
            delta_cols: 0,
            delta_rows: rows,
            granularity: trowser_ipc::layout::ScrollGranularity::Line,
        }
    }

    /// One page down in the document's main scroller.
    const fn scroll_page() -> InputEvent {
        InputEvent::Scroll {
            point: None,
            delta_cols: 0,
            delta_rows: 1,
            granularity: trowser_ipc::layout::ScrollGranularity::Page,
        }
    }
}
