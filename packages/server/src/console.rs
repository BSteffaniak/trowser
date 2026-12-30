//! What the pages of a tab logged, for clients.

use trowser_browser::ConsoleCursor;
use trowser_ipc::Response;
use trowser_session_models::TabId;

use crate::{TabEngine, TabError, TabResult, TrowserServer};

/// Entries one answer holds at most.
const MAX_ENTRIES: usize = 500;
/// The text one answer holds, in bytes.
const MAX_BYTES: usize = 256 * 1024;

impl TrowserServer {
    pub(crate) async fn handle_console(
        &self,
        tab: Option<TabId>,
        after: Option<ConsoleCursor>,
        limit: u32,
    ) -> Response {
        match self.console_tab(tab).await {
            Ok(tab_id) => {
                self.catch_up_console(&tab_id).await;
                let limit = usize::try_from(limit).map_or(MAX_ENTRIES, |n| n.min(MAX_ENTRIES));
                let part = self.consoles.read(&tab_id, after, limit, MAX_BYTES);
                Response::Console { tab_id, part }
            }
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    pub(crate) async fn handle_clear_console(&self, tab: Option<TabId>) -> Response {
        match self.console_tab(tab).await {
            Ok(tab_id) => {
                self.catch_up_console(&tab_id).await;
                self.consoles.clear(&tab_id);
                Response::Ok
            }
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    /// The tab whose console is meant: `tab`, or the active one. One that still loads counts,
    /// since its page may be logging.
    async fn console_tab(&self, tab: Option<TabId>) -> TabResult<TabId> {
        let state = self.state.lock().await;
        let tab_id = (tab.or_else(|| state.active_tab.clone()))
            .ok_or_else(|| TabError::Other("no active tab".to_string()))?;
        let is_known = state.loading.contains_key(&tab_id) || state.tabs.contains_key(&tab_id);
        drop(state);
        if is_known {
            Ok(tab_id)
        } else {
            Err(TabError::Other(format!("unknown tab {}", tab_id.as_str())))
        }
    }

    /// Lets Chromium say what a tab of its logged. (Native tabs log right into the store.)
    async fn catch_up_console(&self, tab_id: &TabId) {
        let is_cdp = (self.state.lock().await.tabs.get(tab_id))
            .is_some_and(|tab| tab.engine == TabEngine::Cdp);
        // Whoever has the browser reads its events, too: no need to wait for a page that loads.
        if is_cdp
            && let Ok(mut browser) = self.browser.try_lock()
            && let Some(browser) = browser.as_mut()
        {
            // (Without a connection there is nothing new. The next request to the page says so.)
            let _ = browser.catch_up(tab_id).await;
        }
    }
}

#[cfg(all(test, feature = "native-scripts"))]
mod tests {
    use trowser_browser::{ConsoleCursor, ConsoleKind, ConsoleLevel, ConsolePart};
    use trowser_config::{ConfigPaths, TrowserConfig};
    use trowser_ipc::{BackendPreference, Request, Response};
    use trowser_session_models::TabId;

    use crate::TrowserServer;

    async fn open(server: &TrowserServer, url: &str) -> TabId {
        let request = Request::Open {
            url: url.to_string(),
            viewport: None,
            backend: Some(BackendPreference::Native),
        };
        match server.handle_request(request).await {
            Response::Opened { tab_id } => tab_id,
            other => panic!("{other:?}"),
        }
    }

    async fn read(
        server: &TrowserServer,
        tab: Option<&TabId>,
        after: Option<ConsoleCursor>,
    ) -> ConsolePart {
        let request = Request::Console {
            tab_id: tab.cloned(),
            after,
            limit: 100,
        };
        match server.handle_request(request).await {
            Response::Console { part, .. } => part,
            other => panic!("{other:?}"),
        }
    }

    fn texts(part: &ConsolePart) -> Vec<&str> {
        let messages = part
            .entries
            .iter()
            .filter(|e| e.kind == ConsoleKind::Message);
        messages.map(|e| e.text.as_str()).collect()
    }

    #[tokio::test]
    async fn a_tab_keeps_what_its_pages_log() {
        let dir = std::env::temp_dir().join(format!("trowser-console-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let page = |name: &str, script: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("<p>{name}</p><script>{script}</script>")).unwrap();
            path.to_string_lossy().into_owned()
        };
        let first = page(
            "first.html",
            "console.log('hi', 1); console.warn('\\x1b[2Jcareful'); console.error('same'); \
             console.error('same');\nmissing();",
        );
        let second = page("second.html", "console.debug('second')");
        let server = TrowserServer::new(ConfigPaths::rooted(&dir), TrowserConfig::default());

        let tab = open(&server, &first).await;
        let part = read(&server, None, None).await;
        assert_eq!(part.entries[0].kind, ConsoleKind::Navigation);
        assert!(part.entries[0].text.ends_with("first.html"), "{part:?}");
        let said = texts(&part);
        assert_eq!(said[..3], ["hi 1", "\\x1b[2Jcareful", "same"]);
        assert!(said[3].contains("missing is not defined"), "{said:?}");
        assert_eq!(part.entries[1].level, ConsoleLevel::Info);
        assert_eq!(part.entries[2].level, ConsoleLevel::Warn);
        assert_eq!(part.entries[3].repeated, 2);
        assert_eq!(part.entries[4].level, ConsoleLevel::Error);
        let from = |entry: usize, line: &str| {
            let source = part.entries[entry].source.as_deref();
            source.is_some_and(|source| source.ends_with(line))
        };
        assert!(from(1, "first.html:1"), "{part:?}");
        assert!(from(4, "first.html:2"), "{part:?}");

        // The next page adds to it, and so does a tab that sleeps and wakes.
        let navigate = Request::NavigateActive {
            url: second,
            viewport: None,
        };
        server.handle_request(navigate).await;
        let next = read(&server, Some(&tab), part.next).await;
        assert_eq!(texts(&next), ["second"]);
        assert_eq!(next.entries[0].kind, ConsoleKind::Navigation);
        server.close_engine_tabs(std::slice::from_ref(&tab)).await;
        assert_eq!(read(&server, Some(&tab), None).await.entries.len(), 7);

        // Other tabs have their own.
        let other = open(&server, &first).await;
        assert_eq!(read(&server, Some(&other), None).await.entries.len(), 5);
        let clear = Request::ClearConsole {
            tab_id: Some(tab.clone()),
        };
        assert_eq!(server.handle_request(clear).await, Response::Ok);
        assert_eq!(read(&server, Some(&tab), None).await.entries, []);
        assert_eq!(read(&server, Some(&other), None).await.entries.len(), 5);

        // It ends with its tab.
        let close = Request::CloseTab {
            tab_id: tab.clone(),
        };
        server.handle_request(close).await;
        let gone = Request::Console {
            tab_id: Some(tab),
            after: None,
            limit: 1,
        };
        let answer = server.handle_request(gone).await;
        assert!(matches!(answer, Response::Error { .. }), "{answer:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
