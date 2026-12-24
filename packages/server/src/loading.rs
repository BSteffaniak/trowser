//! Tabs whose first page is still loading: listed like the others, and closed at once.

use tokio::sync::watch;

use super::{Arc, SemanticPage, TabEngine, TabId, TabSummary, TrowserServer};

/// Whether a loading tab was closed, for whoever works on its page.
#[derive(Debug, Clone)]
pub struct Closed(Arc<watch::Sender<bool>>);

impl Closed {
    /// Waits until the tab is closed.
    pub async fn wait(&self) {
        // (The sender lives as long as `self`.)
        let _ = self.0.subscribe().wait_for(|closed| *closed).await;
    }

    pub fn is_closed(&self) -> bool {
        *self.0.borrow()
    }
}

/// A tab whose first page is loading.
#[derive(Debug, Clone)]
pub struct LoadingTab {
    url: String,
    engine: TabEngine,
    /// Whether the tab may move to Chromium when the native engine fails.
    fallback: bool,
    closed: Closed,
}

/// What a tab at `url` is called until its page has a title.
fn loading_title(url: &str) -> String {
    format!("Loading: {url}")
}

impl LoadingTab {
    pub fn summary(&self, id: &TabId) -> TabSummary {
        TabSummary {
            id: id.clone(),
            url: self.url.clone(),
            title: loading_title(&self.url),
            backend: Some(self.engine.backend()),
            backend_fallback: self.fallback,
            // (It has no page to go back from.)
            history: Some(super::TabHistory::default()),
            ..TabSummary::default()
        }
    }
}

/// A loading tab as a session keeps it: the next daemon does not load it before it is shown.
pub fn forget_loading(tab: &mut TabSummary) {
    if tab.title == loading_title(&tab.url) {
        tab.title.clone_from(&tab.url);
    }
}

impl TrowserServer {
    /// Lists `tab_id` as loading `url`.
    pub(crate) async fn begin_loading(
        &self,
        tab_id: &TabId,
        url: &str,
        engine: TabEngine,
        fallback: bool,
    ) -> Closed {
        let closed = Closed(Arc::new(watch::Sender::new(false)));
        self.state.lock().await.loading.insert(
            tab_id.clone(),
            LoadingTab {
                url: url.to_string(),
                engine,
                fallback,
                closed: closed.clone(),
            },
        );
        closed
    }

    /// The page of `tab_id` loaded: shows it, unless the tab was closed meanwhile. Returns
    /// whether it was still open.
    pub(crate) async fn finish_loading(
        &self,
        tab_id: &TabId,
        page: SemanticPage,
        engine: TabEngine,
        fallback: bool,
    ) -> bool {
        let mut state = self.state.lock().await;
        if state.loading.remove(tab_id).is_none() {
            return false;
        }
        if fallback && engine == TabEngine::Native {
            state.auto_tabs.insert(tab_id.clone());
        }
        state.show_page(tab_id.clone(), page, Some(engine));
        drop(state);
        true
    }

    /// Closes `tab_id` if it is loading, without waiting for whatever loads it. Returns
    /// whether it was.
    pub(crate) async fn close_loading(&self, tab_id: &TabId) -> bool {
        let loading = self.state.lock().await.loading.remove(tab_id);
        loading.is_some_and(|tab| {
            tab.closed.0.send_replace(true);
            true
        })
    }

    /// The closing of `tab_id`, if it is loading.
    pub(crate) async fn loading_closed(&self, tab_id: &TabId) -> Option<Closed> {
        let state = self.state.lock().await;
        state.loading.get(tab_id).map(|tab| tab.closed.clone())
    }
}
