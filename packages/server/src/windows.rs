//! Windows linked across tabs: `target` links and `window.open` open tabs (reusing a tab a
//! name already names), and a tab opened without `noopener` is linked with its opener.
//!
//! Each tab's page has its own engine heap on its own worker thread, so linked pages cannot
//! share windows as one agent's do. The daemon carries their messages instead: a page's
//! `postMessage` on a linked window reaches here serialized (`Activation::PostMessage`) and is
//! delivered to the other tab's page (`WindowEvent::Message`), which checks the target origin.

use trowser_ipc::Response;
use trowser_ipc::layout::{Activation, WindowEvent};
use trowser_session_models::TabId;

use crate::{TrowserServer, run_blocking};

/// How many replies a message may set off before the daemon stops routing them.
const MAX_ROUTING_DEPTH: u32 = 8;

/// The origin of `url` as pages see it (`scheme://host[:port]`, `null` for others).
fn origin_of(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "null".to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() || !matches!(scheme, "http" | "https") {
        return "null".to_string();
    }
    let host = match (scheme, host.rsplit_once(':')) {
        ("http", Some((name, "80"))) | ("https", Some((name, "443"))) => name,
        _ => host,
    };
    format!("{scheme}://{host}")
}

impl TrowserServer {
    /// `target` links and `window.open` from `opener`: navigate the tab `target` names, or
    /// open a tab (named `target` unless `_blank`), and link it with the opener's window
    /// `handle` unless `noopener`. Returns a notice for the user.
    pub(crate) async fn open_window(
        &self,
        opener: &TabId,
        href: String,
        target: String,
        noopener: bool,
        handle: u64,
    ) -> String {
        let url = if href.is_empty() {
            "about:blank".to_string()
        } else {
            href
        };
        let named = (!target.eq_ignore_ascii_case("_blank")).then_some(target);
        let existing = {
            let state = self.state.lock().await;
            named
                .as_ref()
                .and_then(|name| state.window_names.get(name))
                .filter(|tab| state.tabs.contains_key(*tab))
                .cloned()
        };
        let tab = if let Some(tab) = existing {
            match self.navigate_tab(&tab, &url, None).await {
                Ok(page) => self.store_page_state(tab.clone(), page).await,
                Err(error) => return format!("could not open {url}: {error}"),
            }
            tab
        } else {
            // On the opener's engine: linked pages message each other in native tabs.
            let backend = (self.tab_engine(opener).await == crate::TabEngine::Native)
                .then_some(trowser_ipc::BackendPreference::Native);
            let opener_session = (!noopener).then_some(opener);
            match Box::pin(self.open_url(url.clone(), None, None, backend, opener_session)).await {
                Response::Opened { tab_id } => tab_id,
                Response::Error { message } => {
                    return format!("could not open {url} in a new tab: {message}");
                }
                _ => return format!("could not open {url} in a new tab"),
            }
        };
        {
            let mut state = self.state.lock().await;
            if let Some(name) = named {
                state.window_names.insert(name, tab.clone());
            }
            if !noopener && handle != 0 {
                state
                    .window_links
                    .insert((opener.clone(), handle), (tab.clone(), 0));
                state
                    .window_links
                    .insert((tab.clone(), 0), (opener.clone(), handle));
            }
        }
        if !noopener && handle != 0 {
            self.window_event(&tab, WindowEvent::Opened, 0).await;
        }
        format!("opened {url} in a new tab")
    }

    /// A page's `postMessage` on the linked window `handle` of `from`.
    pub(crate) async fn post_to_window(
        &self,
        from: &TabId,
        handle: u64,
        data: String,
        target_origin: String,
        depth: u32,
    ) {
        let peer = self
            .state
            .lock()
            .await
            .window_links
            .get(&(from.clone(), handle))
            .cloned();
        let Some((to, to_handle)) = peer else {
            return;
        };
        let origin = self.tab_origin(from).await;
        let event = WindowEvent::Message {
            handle: to_handle,
            data,
            origin,
            target_origin,
        };
        Box::pin(self.window_event(&to, event, depth + 1)).await;
    }

    /// A page closed the window `handle` it opened: close that tab.
    pub(crate) async fn close_window(&self, from: &TabId, handle: u64) {
        if handle == 0 {
            return;
        }
        let peer = self
            .state
            .lock()
            .await
            .window_links
            .get(&(from.clone(), handle))
            .cloned();
        if let Some((tab, _)) = peer {
            Box::pin(self.handle_close_tab(tab)).await;
        }
    }

    /// `closed` closed: forget the names that pointed at it and tell the pages linked with it.
    pub(crate) async fn forget_windows(&self, closed: &TabId) {
        let peers: Vec<(TabId, u64)> = {
            let mut state = self.state.lock().await;
            state.window_names.retain(|_, tab| tab != closed);
            state.hidden_tabs.remove(closed);
            let ours: Vec<(TabId, u64)> = state
                .window_links
                .keys()
                .filter(|(tab, _)| tab == closed)
                .cloned()
                .collect();
            let mut peers = Vec::new();
            for key in ours {
                if let Some(peer) = state.window_links.remove(&key) {
                    state.window_links.remove(&peer);
                    peers.push(peer);
                }
            }
            drop(state);
            peers
        };
        for (tab, handle) in peers {
            self.window_event(&tab, WindowEvent::Closed { handle }, 0)
                .await;
        }
    }

    async fn tab_origin(&self, tab: &TabId) -> String {
        let Ok(native) = self.native_browser().await else {
            return "null".to_string();
        };
        native
            .current_url(tab)
            .map_or_else(|| "null".to_string(), |url| origin_of(&url))
    }

    /// Deliver `event` to `tab`'s page and carry out what it asked for in response: messages
    /// and closes of linked windows now, everything else at the tab's next visual request.
    async fn window_event(&self, tab: &TabId, event: WindowEvent, depth: u32) {
        if depth > MAX_ROUTING_DEPTH {
            return;
        }
        let Ok(native) = self.native_browser().await else {
            return;
        };
        let target = tab.clone();
        let Ok(activations) = run_blocking(move || native.window_event(&target, event)).await
        else {
            return;
        };
        self.route_window_activations(tab, activations, depth).await;
    }

    /// Carry out what `tab`'s page asked for outside input: messages and closes of linked
    /// windows now, everything else at the tab's next visual request.
    pub(crate) async fn route_window_activations(
        &self,
        tab: &TabId,
        activations: Vec<Activation>,
        depth: u32,
    ) {
        let mut pending = Vec::new();
        for activation in activations {
            // Order matters (a window.open, then a message to it): once something waits for
            // the visual request, what follows waits with it.
            if !pending.is_empty() {
                pending.push(activation);
                continue;
            }
            match activation {
                Activation::PostMessage {
                    handle,
                    data,
                    target_origin,
                } => {
                    Box::pin(self.post_to_window(tab, handle, data, target_origin, depth)).await;
                }
                Activation::CloseWindow { handle } => self.close_window(tab, handle).await,
                other => pending.push(other),
            }
        }
        if !pending.is_empty() {
            self.state
                .lock()
                .await
                .visual_pending
                .entry(tab.clone())
                .or_default()
                .extend(pending);
        }
    }

    /// `tab` loaded a new document: if it was opened by another tab, its new page's
    /// `window.opener` is that tab again (the opener survives navigation of the opened
    /// context; only its window objects are new).
    pub(crate) async fn relink_opened(&self, tab: &TabId) {
        let opened = self
            .state
            .lock()
            .await
            .window_links
            .contains_key(&(tab.clone(), 0));
        if opened {
            self.window_event(tab, WindowEvent::Opened, 0).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::origin_of;

    #[test]
    fn origins_drop_default_ports_and_paths() {
        assert_eq!(origin_of("https://a.test:443/x?y"), "https://a.test");
        assert_eq!(origin_of("http://a.test:8080/"), "http://a.test:8080");
        assert_eq!(origin_of("https://user@a.test/"), "https://a.test");
        assert_eq!(origin_of("file:///tmp/x.html"), "null");
        assert_eq!(origin_of("about:blank"), "null");
    }
}
