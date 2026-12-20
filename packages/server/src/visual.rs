//! Visual page mode for native tabs: the daemon lays the tab's document out
//! on the client's cells, sends it as a [`VisualFrame`] (a delta against the
//! frame the client last received when possible), and dispatches the
//! client's input to the document.

use std::sync::Arc;

use trowser_browser_native::{HistoryMode, get_submission_url};
use trowser_ipc::layout::{Activation, CellRect, InputEvent, LayoutSnapshot, NodeId};
use trowser_ipc::{Response, ViewportHint, VisualFrame, VisualUpdate};
use trowser_session_models::TabId;

use crate::{TabEngine, TabError, TabResult, TrowserServer, run_blocking};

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

/// What visual input led to, besides a new layout.
#[derive(Debug, Default)]
struct InputResult {
    navigated: bool,
    notice: Option<String>,
    reveal: Option<CellRect>,
    focus: Option<NodeId>,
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
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            self.visual_update(&tab_id, viewport, base, InputResult::default())
                .await
        }
        .await;
        visual_response(result)
    }

    pub(crate) async fn handle_visual_input(
        &self,
        events: Vec<InputEvent>,
        viewport: ViewportHint,
        base: Option<u64>,
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            let native = self.native_awake(&tab_id, None).await?;
            let mut result = InputResult::default();
            let current = native.current_url(&tab_id).unwrap_or_default();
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
                for activation in outcome.activations {
                    match activation {
                        Activation::Link { href, .. } | Activation::Navigate { href } => {
                            if let Some(fragment) = same_document_fragment(&current, &href) {
                                result.reveal = self.visual_anchor(&tab_id, fragment).await;
                            } else {
                                target.get_or_insert(href);
                            }
                        }
                        Activation::Submit {
                            action,
                            method,
                            fields,
                            ..
                        } => {
                            if method == "get" {
                                target.get_or_insert_with(|| {
                                    get_submission_url(&current, action.as_deref(), &fields)
                                });
                            } else {
                                result.notice = Some(format!(
                                    "{} form submission is not supported by the native backend yet",
                                    method.to_ascii_uppercase()
                                ));
                            }
                        }
                        Activation::Toggled { .. } | Activation::HostMessage { .. } => {}
                    }
                }
            }
            if let Some(url) = target {
                let viewport = Some(viewport.semantic_viewport());
                match self
                    .native_load(&tab_id, &url, HistoryMode::Push, viewport)
                    .await
                {
                    Ok(page) => {
                        self.store_page_state(tab_id.clone(), page).await;
                        self.forget_visual(&tab_id).await;
                        result.navigated = true;
                        result.focus = None;
                    }
                    Err(error) => result.notice = Some(format!("could not open {url}: {error}")),
                }
            } else if changed {
                self.mark_semantic_stale(&tab_id).await;
            }
            self.visual_update(&tab_id, viewport, base, result).await
        }
        .await;
        visual_response(result)
    }

    /// Lay the tab out and build its frame against `base` when the daemon
    /// still holds that frame.
    async fn visual_update(
        &self,
        tab_id: &TabId,
        viewport: ViewportHint,
        base: Option<u64>,
        result: InputResult,
    ) -> TabResult<VisualUpdate> {
        let native = self.native_awake(tab_id, None).await?;
        let snapshot = {
            let (native, tab) = (Arc::clone(&native), tab_id.clone());
            let (cols, rows) = (viewport.width_cells, viewport.height_cells);
            Arc::new(run_blocking(move || native.visual_layout(&tab, cols, rows)).await?)
        };
        let mut state = self.state.lock().await;
        state.next_visual_generation = state.next_visual_generation.saturating_add(1);
        let generation = state.next_visual_generation;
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
            .map(|tab| (tab.url.clone(), tab.title.clone()))
            .unwrap_or_default();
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
        })
    }

    async fn visual_anchor(&self, tab_id: &TabId, fragment: &str) -> Option<CellRect> {
        let state = self.state.lock().await;
        let rect = state.visual.get(tab_id).and_then(|base| {
            base.snapshot
                .anchors
                .iter()
                .find(|anchor| anchor.name == fragment)
                .map(|anchor| anchor.rect)
        });
        drop(state);
        rect
    }

    pub(crate) async fn forget_visual(&self, tab_id: &TabId) {
        self.state.lock().await.visual.remove(tab_id);
    }

    async fn mark_semantic_stale(&self, tab_id: &TabId) {
        let mut state = self.state.lock().await;
        if let Some(tab) = state.tabs.get_mut(tab_id) {
            tab.semantic_stale = true;
        }
    }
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
    use trowser_ipc::{BandUpdate, Request, Response, ViewportHint, VisualUpdate};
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
        let dir = std::env::temp_dir().join(format!("trowser-visual-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let filler = "<p>Filler paragraph.</p>".repeat(80);
        std::fs::write(
            dir.join("index.html"),
            format!(
                "<title>Index</title><h1>Home</h1><p><a href=\"next.html\">Next</a></p>\
                 <form><input name=\"q\"></form>{filler}"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("next.html"), "<title>Next</title><h1>Second</h1>").unwrap();
        let mut config = TrowserConfig::default();
        config.browser.backend = BackendSelection::Cdp;
        config.browser.native_scripts = false;
        // Open through the internals: the request handlers persist the
        // session in the user's state directory.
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

        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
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
            },
        )
        .await;
        assert!(clicked.navigated);
        assert_eq!(clicked.title, "Next");
        let next = clicked.frame.apply(Some(&base.1)).expect("apply");
        assert!(next.runs.iter().any(|run| run.text.contains("Second")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
