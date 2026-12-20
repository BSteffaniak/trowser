//! Visual page mode for native tabs: the daemon lays the tab's document out
//! on the client's cells, sends it as a [`VisualFrame`] (a delta against the
//! frame the client last received when possible), and dispatches the
//! client's input to the document.

use std::sync::Arc;

use trowser_browser_native::{FormSubmission, HistoryMode, find_in_layout};
use trowser_ipc::layout::{Activation, CellRect, InputEvent, LayoutSnapshot, NodeId};
use trowser_ipc::{Response, ViewportHint, VisualFrame, VisualMatch, VisualUpdate};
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
    /// The find query whose matches the frame carries.
    find: Option<String>,
    navigated: bool,
    notice: Option<String>,
    reveal: Option<CellRect>,
    focus: Option<NodeId>,
}

/// Where visual input sends the tab.
#[derive(Debug)]
enum Navigation {
    /// A link or script navigation.
    Url(String),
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
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            let result = InputResult {
                find,
                ..InputResult::default()
            };
            self.visual_update(&tab_id, viewport, base, result).await
        }
        .await;
        visual_response(result)
    }

    pub(crate) async fn handle_visual_input(
        &self,
        events: Vec<InputEvent>,
        viewport: ViewportHint,
        base: Option<u64>,
        find: Option<String>,
    ) -> Response {
        let result = async {
            let tab_id = self.active_native_tab().await?;
            let native = self.native_awake(&tab_id, None).await?;
            let mut result = InputResult {
                find,
                ..InputResult::default()
            };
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
                Activation::Link { href, .. } | Activation::Navigate { href } => {
                    if let Some(fragment) = same_document_fragment(current, &href) {
                        result.reveal = self.visual_anchor(tab_id, fragment).await;
                    } else {
                        target = Some(Navigation::Url(href));
                    }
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
                Activation::Toggled { .. } | Activation::HostMessage { .. } => {}
            }
        }
        target
    }

    /// Navigate the tab to `navigation`, adding a history entry.
    async fn visual_navigate(
        &self,
        tab_id: &TabId,
        navigation: Navigation,
        viewport: ViewportHint,
        result: &mut InputResult,
    ) {
        let viewport = Some(viewport.semantic_viewport());
        let loaded = match &navigation {
            Navigation::Url(url) => {
                self.native_load(tab_id, url, HistoryMode::Push, viewport)
                    .await
            }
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
                    Navigation::Url(url) => format!("could not open {url}: {error}"),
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
        let tab = tab_id.clone();
        run_blocking(move || native.commit(&tab, &document, HistoryMode::Push, viewport)).await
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
        let matches = result
            .find
            .as_deref()
            .filter(|query| !query.is_empty())
            .map_or_else(Vec::new, |query| {
                find_in_layout(&snapshot, query)
                    .into_iter()
                    .map(|found| VisualMatch {
                        context: found.context,
                        source: found.source,
                        rects: found.rects,
                    })
                    .collect()
            });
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
        let filler = "<p>Filler paragraph.</p>".repeat(80);
        let (server, dir) = native_server(
            "visual",
            &format!(
                "<title>Index</title><h1>Home</h1><p><a href=\"next.html\">Next</a></p>\
                 <form><input name=\"q\"></form>{filler}"
            ),
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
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
    async fn native_server(name: &str, index: &str) -> (TrowserServer, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("trowser-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), index).unwrap();
        std::fs::write(dir.join("next.html"), "<title>Next</title><h1>Second</h1>").unwrap();
        let mut config = TrowserConfig::default();
        config.browser.backend = BackendSelection::Cdp;
        config.browser.native_scripts = false;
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

    #[tokio::test]
    async fn post_forms_navigate_the_tab() {
        let (server, dir) = native_server(
            "visual-post",
            "<title>Index</title><form method=post action=next.html>\
             <input name=q value=x><button>Send</button></form>",
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let first = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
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
        )
        .await;
        let viewport = ViewportHint::from_terminal_cells(60, 20);
        let found = visual(
            &server,
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: Some("needle".to_string()),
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
            },
        )
        .await;
        assert_eq!(without.matches, Vec::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
