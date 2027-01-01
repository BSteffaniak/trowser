//! Settling: letting a page that has loaded do the work it put off until after its load, for a
//! client that reads it once (`trowser open --non-interactive`, `trowser print`) or shows it
//! meanwhile (interactive mode, for Chromium's tabs), and before an
//! automatically chosen native tab whose page is still empty moves to Chromium.
//!
//! Outside visual mode nothing ticks a native tab, so a page rendered from a timer (React
//! renders from one) would be read before it renders. [`Settling`] says how long to go on.
//! Chromium runs its pages by itself, but they are read at their load too, so its tabs settle
//! by the same rule before they are read again.
//!
//! Navigations its timers ask for are not followed: they wait for the tab's next visual
//! request, as a background tab's do.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, oneshot, watch};
use trowser_browser::settle::{SettleStep, Settling};
use trowser_browser_native::{NativeBrowser, NetworkWait, page_is_empty};
use trowser_ipc::{NATIVE_FALLBACK_TIMEOUT, OPEN_TIMEOUT, Response, SettleState};
use trowser_render::{SemanticPage, SemanticViewport};
use trowser_session_models::TabId;

use crate::{TabEngine, TabError, TabResult, TrowserServer, run_blocking};

/// The longest a page is given in all once it has loaded, slow script turns and fetches included.
const SETTLE_LIMIT: Duration = Duration::from_secs(10);

/// When a page in Chromium is read again at the latest: [`SETTLE_LIMIT`] includes that.
const READ_AT: Duration = Duration::from_secs(9);

/// How long a page that is empty at its load may take to render something before its tab moves
/// to Chromium: time by the clock, slow script turns and fetches included.
const EMPTY_PAGE_WAIT: Duration = Duration::from_secs(1);

/// The time between two looks at a page that loads, when nothing comes for it.
const LOAD_INTERVAL: Duration = Duration::from_millis(20);

/// How long a page that has just loaded leaves its scripts at most for a client to ask how it
/// looks, which one that shows it does at once. A long script would keep it waiting.
const FIRST_LOOK_WAIT: Duration = Duration::from_millis(20);

/// The time between two reads of a page that is empty while it loads.
const EMPTY_READ_INTERVAL: Duration = Duration::from_millis(100);

/// Tells whoever waits for a tab that it closes.
#[derive(Debug, Clone)]
pub struct Closing(broadcast::Sender<TabId>);

impl Default for Closing {
    fn default() -> Self {
        Self(broadcast::Sender::new(64))
    }
}

impl Closing {
    /// `tab` closes now.
    pub fn announce(&self, tab: &TabId) {
        // (Nobody has to be waiting.)
        let _ = self.0.send(tab.clone());
    }
}

/// Tells those that wait for pages that something happened for any of them: it came from the
/// network, or a client has seen one.
#[derive(Debug, Clone)]
pub struct Arrivals(watch::Sender<u64>);

impl Default for Arrivals {
    fn default() -> Self {
        Self(watch::Sender::new(0))
    }
}

impl Arrivals {
    /// It happened (also when a page is done with its load).
    pub fn announce(&self) {
        self.0.send_modify(|count| *count = count.wrapping_add(1));
    }

    fn listen(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }
}

/// Waits for `wait`, or until something comes that `arrivals` did not tell about.
async fn wait_or_arrival(wait: Duration, arrivals: &mut watch::Receiver<u64>) {
    // (Out of time: there was nothing. The sender lives as long as the server.)
    let _ = tokio::time::timeout(wait, arrivals.changed()).await;
}

fn stopping() -> TabError {
    TabError::Interrupted("the daemon is stopping".to_string())
}

/// A native tab whose page settles.
struct SettlingTab<'a> {
    server: &'a TrowserServer,
    tab: &'a TabId,
    settling: Settling,
    next_wake: Option<Duration>,
    network: NetworkWait,
    arrivals: watch::Receiver<u64>,
}

/// What a step of a settling page came to.
enum Step {
    /// Its due work ran, and changed it or not.
    Ran { changed: bool },
    /// There is no more to wait for.
    Done(SettleState),
}

/// What a step of a page that loads came to.
enum LoadStep {
    /// Its due work ran.
    Ran,
    /// All it needs is there.
    Loaded,
}

impl<'a> SettlingTab<'a> {
    /// Asks before the first tick: a page with nothing due (no scripts, or scripts that were
    /// stopped at a bound) is never ticked.
    async fn new(
        server: &'a TrowserServer,
        native: Arc<NativeBrowser>,
        tab: &'a TabId,
        max_wait: Duration,
    ) -> TabResult<Self> {
        let asked = tab.clone();
        // (Before the look at the page, so nothing that comes goes unnoticed.)
        let arrivals = server.arrivals.listen();
        let (next_wake, network) =
            run_blocking(move || Ok((native.next_wake(&asked)?, native.network_wait(&asked)?)))
                .await?;
        Ok(Self {
            server,
            tab,
            settling: Settling::in_turns(max_wait),
            next_wake,
            network,
            arrivals,
        })
    }

    /// Waits for the page's next work and runs it, unless the page has settled.
    async fn step(&mut self) -> TabResult<Step> {
        // (A response that is read as it comes may have no end.)
        let next = if self.network.is_loading() {
            self.settling.next_loading(self.next_wake)
        } else {
            self.settling.next(self.next_wake)
        };
        match next {
            SettleStep::Settled => return Ok(Step::Done(SettleState::Settled)),
            SettleStep::OutOfTime => return Ok(Step::Done(SettleState::Running)),
            SettleStep::Wait(wait) if self.network.is_loading() => {
                wait_or_arrival(wait, &mut self.arrivals).await;
            }
            SettleStep::Wait(wait) => tokio::time::sleep(wait).await,
        }
        self.arrivals.mark_unchanged();
        let ran = Instant::now();
        let tick = self.server.tick_to_its_end(self.tab).await?;
        self.settling.ran(ran.elapsed(), tick.changed);
        self.next_wake = tick.next_wake;
        self.network = tick.network;
        Ok(Step::Ran {
            changed: tick.changed,
        })
    }
}

/// How long a page is kept for going back to it.
const KEPT_TIME: Duration = Duration::from_mins(10);

impl TrowserServer {
    /// Has the pages that `native` keeps for going back go once they were kept for long.
    fn forget_kept_pages(&self, native: &Arc<NativeBrowser>) {
        if self.config.resources.kept_pages == 0
            || self
                .forgetting
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let (server, native) = (self.clone(), Arc::clone(native));
        self.lifecycle.spawn(async move {
            loop {
                tokio::time::sleep(KEPT_TIME / 10).await;
                let engine = Arc::clone(&native);
                let left = run_blocking(move || Ok(engine.forget_kept_pages(KEPT_TIME))).await;
                if left.is_ok_and(|left| left > 0) {
                    continue;
                }
                break;
            }
            (server.forgetting).store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }

    /// Has the page `tab` just loaded in `native` go on with what still loads (its scripts,
    /// and stylesheets and images that took long), whether or not a client looks at it.
    pub(crate) async fn finish_page(&self, tab: &TabId, native: Arc<NativeBrowser>) {
        self.forget_kept_pages(&native);
        let load = {
            let mut state = self.state.lock().await;
            let load = state.next_activity_seq();
            state.finishing.insert(tab.clone(), load);
            load
        };
        let (server, tab) = (self.clone(), tab.clone());
        let mut looks = self.looks.listen();
        self.lifecycle.spawn(async move {
            let until = Instant::now() + OPEN_TIMEOUT;
            wait_or_arrival(FIRST_LOOK_WAIT, &mut looks).await;
            while Instant::now() < until && server.is_finishing(&tab, load).await {
                match server.load_step(&native, &tab).await {
                    Ok(LoadStep::Ran) => {}
                    Ok(LoadStep::Loaded) | Err(_) => break,
                }
            }
            let mut state = server.state.lock().await;
            if state.finishing.get(&tab) == Some(&load) {
                state.finishing.remove(&tab);
                drop(state);
                server.arrivals.announce();
            }
        });
    }

    /// Whether `load` is the latest of `tab`, and not all there yet.
    async fn is_finishing(&self, tab: &TabId, load: u64) -> bool {
        self.state.lock().await.finishing.get(tab) == Some(&load)
    }

    /// Runs what `tab`'s page has due while it loads, after a moment.
    async fn load_step(&self, native: &Arc<NativeBrowser>, tab: &TabId) -> TabResult<LoadStep> {
        let mut arrivals = self.arrivals.listen();
        let (engine, asked) = (Arc::clone(native), tab.clone());
        let (next_wake, network) = run_blocking(move || {
            if engine.has_tab(&asked) {
                Ok((engine.next_wake(&asked)?, engine.network_wait(&asked)?))
            } else {
                Ok((None, NetworkWait::Nothing))
            }
        })
        .await?;
        if network != NetworkWait::Document {
            return Ok(LoadStep::Loaded);
        }
        let wait = next_wake.map_or(LOAD_INTERVAL, |wake| wake.min(LOAD_INTERVAL));
        if !wait.is_zero() {
            wait_or_arrival(wait, &mut arrivals).await;
        }
        self.tick_to_its_end(tab).await?;
        Ok(LoadStep::Ran)
    }

    /// Waits until the page of the native `tab` has loaded, at most for `limit`.
    async fn loaded(&self, tab: &TabId, limit: Duration) {
        let until = Instant::now() + limit;
        let mut arrivals = self.arrivals.listen();
        while Instant::now() < until && self.state.lock().await.finishing.contains_key(tab) {
            wait_or_arrival(LOAD_INTERVAL, &mut arrivals).await;
        }
    }

    pub(crate) async fn handle_settle(&self, tab: Option<TabId>, max_wait_ms: u32) -> Response {
        let started = Instant::now();
        // Whoever wants the page settled does not ask how it looks before.
        self.looks.announce();
        // (Before the look at the tab, so no closing goes unnoticed.)
        let closing = self.closing.0.subscribe();
        let active = match tab {
            Some(tab) => Some(tab),
            None => self.active_tab_id().await,
        };
        let result = match active {
            Some(tab) => {
                let max_wait = Duration::from_millis(u64::from(max_wait_ms)).min(SETTLE_LIMIT);
                let limit = OPEN_TIMEOUT + SETTLE_LIMIT;
                self.while_open(closing, &tab, limit, self.settle(&tab, max_wait))
                    .await
                    .map(|settled| settled.unwrap_or(SettleState::Running))
            }
            // Whoever reads the page says what is missing.
            None => Ok(SettleState::Unsupported),
        };
        match result {
            Ok(state) => Response::Settled {
                state,
                waited_ms: u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX),
            },
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    /// Runs `tab`'s work as it becomes due until its page has settled.
    async fn settle(&self, tab: &TabId, max_wait: Duration) -> TabResult<SettleState> {
        let entry = (self.state.lock().await.tabs.get(tab)).map(|tab| {
            (
                tab.engine,
                tab.cached_page.as_ref().is_some_and(|page| page.failed),
            )
        });
        match entry {
            None => {
                return Err(TabError::Other(format!("unknown tab {}", tab.as_str())));
            }
            // (Chromium has a page of its own about the failure, which nobody asked for.)
            Some((TabEngine::Cdp, true)) => return Ok(SettleState::Unsupported),
            Some((TabEngine::Cdp, false)) => return self.settle_in_chromium(tab, max_wait).await,
            Some((TabEngine::Native, _)) => {}
        }
        let native = self.native_awake(tab, None).await?;
        // (It is read as a whole: what loads once it is in view does now.)
        let (engine, read) = (Arc::clone(&native), tab.clone());
        run_blocking(move || engine.set_root_window(&read, None)).await?;
        self.loaded(tab, OPEN_TIMEOUT).await;
        let settled = tokio::time::timeout(SETTLE_LIMIT, async {
            let mut settling = SettlingTab::new(self, native, tab, max_wait).await?;
            loop {
                if let Step::Done(state) = settling.step().await? {
                    return Ok(state);
                }
            }
        });
        settled.await.unwrap_or(Ok(SettleState::Running))
    }

    /// Waits until `tab`'s page in Chromium has settled and reads it again if it did anything.
    /// (Chromium runs the page; its other tabs are served between two looks at this one.)
    async fn settle_in_chromium(&self, tab: &TabId, max_wait: Duration) -> TabResult<SettleState> {
        let settling = (self.browser.lock().await.as_ref())
            .and_then(|browser| browser.settling(tab, max_wait, READ_AT));
        // (Not loaded, or it failed to.)
        let Some(mut settling) = settling else {
            return Ok(SettleState::Unsupported);
        };
        let gone = || TabError::Interrupted("Chromium was stopped".to_string());
        let state = loop {
            let step = (self.browser.lock().await.as_mut())
                .ok_or_else(gone)?
                .settle_step(tab, &mut settling)
                .await?;
            match step {
                SettleStep::Settled => break SettleState::Settled,
                SettleStep::OutOfTime => break SettleState::Running,
                SettleStep::Wait(wait) => {
                    // (A client may look at the page while it waits for a request.)
                    let mut browser = self.browser.lock().await;
                    let page = (browser.as_mut().ok_or_else(gone)?)
                        .read_waiting(tab, &mut settling)
                        .await?;
                    self.update_from_chromium(tab, page).await;
                    drop(browser);
                    tokio::time::sleep(wait).await;
                }
            }
        };
        let mut browser = self.browser.lock().await;
        let page = (browser.as_mut().ok_or_else(gone)?)
            .read_settled(tab, settling)
            .await?;
        self.update_from_chromium(tab, page).await;
        drop(browser);
        Ok(state)
    }

    /// Stores what `tab` in Chromium shows now, if anything new. (Under the browser's lock: a
    /// request that navigates the tab meanwhile stores its page after this one.)
    async fn update_from_chromium(&self, tab: &TabId, page: Option<SemanticPage>) {
        if let Some(page) = page
            && let Some(tab) = self.state.lock().await.tabs.get_mut(tab)
            && tab.engine == TabEngine::Cdp
        {
            tab.update_page(page, tab.last_active_seq);
        }
    }

    /// `page` of the native `tab`, which has just loaded it. If it is empty, the page is first
    /// given the time to load its scripts, and then [`EMPTY_PAGE_WAIT`] to render something
    /// (many sites render all they have from a timer), and is returned as soon as it has.
    ///
    /// # Errors
    ///
    /// * [`TabError::Interrupted`]: the tab was closed meanwhile, or the daemon stops.
    /// * The engine failed.
    pub(crate) async fn unless_empty_at_first(
        &self,
        tab: &TabId,
        page: SemanticPage,
        viewport: Option<SemanticViewport>,
    ) -> TabResult<SemanticPage> {
        if !page_is_empty(&page) {
            return Ok(page);
        }
        let native = self.native_browser().await?;
        // (Listened to before the look at the tab, so no closing goes unnoticed.)
        let while_open = || {
            let closing = self.closing.0.subscribe();
            if native.has_tab(tab) {
                return Ok(closing);
            }
            Err(TabError::Interrupted(format!(
                "tab {} was closed while its page settled",
                tab.as_str()
            )))
        };
        let extract = || {
            let (native, tab) = (Arc::clone(&native), tab.clone());
            run_blocking(move || native.extract(&tab, viewport))
        };
        let loading = async {
            let mut read_at = Instant::now() + EMPTY_READ_INTERVAL;
            loop {
                match self.load_step(&native, tab).await? {
                    LoadStep::Loaded => return Ok(None),
                    LoadStep::Ran if Instant::now() < read_at => {}
                    // (Whether it changed or not: something else may have ticked the page.)
                    LoadStep::Ran => {
                        let page = extract().await?;
                        if !page_is_empty(&page) {
                            return Ok(Some(page));
                        }
                        read_at = Instant::now() + EMPTY_READ_INTERVAL;
                    }
                }
            }
        };
        let loaded = self
            .while_open(while_open()?, tab, NATIVE_FALLBACK_TIMEOUT, loading)
            .await?;
        if let Some(page) = loaded.flatten() {
            return Ok(page);
        }
        let closing = while_open()?;
        let rendered = async {
            let mut settling =
                SettlingTab::new(self, Arc::clone(&native), tab, EMPTY_PAGE_WAIT).await?;
            loop {
                let step = settling.step().await?;
                if matches!(step, Step::Ran { changed: false }) {
                    continue;
                }
                // (Read at the end as well: a tab in visual mode is ticked for that too, so
                // what changed its page may have run there.)
                let page = extract().await?;
                if matches!(step, Step::Done(_)) || !page_is_empty(&page) {
                    return Ok(page);
                }
            }
        };
        let rendered = self
            .while_open(closing, tab, EMPTY_PAGE_WAIT, rendered)
            .await?;
        Ok(rendered.unwrap_or(page))
    }

    /// Does `work` on `tab`'s page until it is done, at most for `limit` (`None`: that was not
    /// enough), and only while the tab is open and the daemon runs.
    async fn while_open<T>(
        &self,
        closing: broadcast::Receiver<TabId>,
        tab: &TabId,
        limit: Duration,
        work: impl Future<Output = TabResult<T>>,
    ) -> TabResult<Option<T>> {
        tokio::select! {
            done = tokio::time::timeout(limit, work) => done.ok().transpose(),
            () = self.closed(closing, tab) => Err(TabError::Interrupted(format!(
                "tab {} was closed while its page settled",
                tab.as_str()
            ))),
            () = self.lifecycle.stopped() => Err(stopping()),
        }
    }

    /// Ticks `tab` in a task of its own: what the page did is recorded even when the settling
    /// that asked for it is over before the page's turn is.
    async fn tick_to_its_end(&self, tab: &TabId) -> TabResult<crate::visual::Tick> {
        let (done, ticked) = oneshot::channel();
        let (server, tab) = (self.clone(), tab.clone());
        self.lifecycle.spawn(async move {
            let _ = done.send(server.tick(&tab).await);
        });
        ticked.await.unwrap_or_else(|_| Err(stopping()))
    }

    /// Waits until `tab` closes.
    async fn closed(&self, mut closing: broadcast::Receiver<TabId>, tab: &TabId) {
        loop {
            match closing.recv().await {
                Ok(closed) if closed == *tab => return,
                Ok(_) => {}
                // Too many closings to keep: the tab may be among those that were lost.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let state = self.state.lock().await;
                    if !state.tabs.contains_key(tab) && !state.loading.contains_key(tab) {
                        return;
                    }
                }
                // (The sender lives as long as `self`.)
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
    }
}
