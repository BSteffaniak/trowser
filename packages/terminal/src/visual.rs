//! Visual page mode: a native tab's cell layout painted with
//! `bmux_html_view`.
//!
//! The daemon owns the document and sends its [`LayoutSnapshot`]; this module
//! holds the client's copy with the caller-owned view state (scroll position
//! and focus) and turns terminal input into document input.

use std::sync::Arc;

use bmux_html_models::{CellRect, FocusRole, InputEvent, LayoutSnapshot, Modifiers, NodeId};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};

/// Hit-id and image-key prefix of the visual view.
pub const VISUAL_VIEW_KEY: &str = "visual";

/// The frame the client holds, which the daemon may send the next frame as a
/// delta of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualBase {
    /// The daemon's frame id.
    pub frame: u64,
    /// The snapshot it carried.
    pub snapshot: Arc<LayoutSnapshot>,
}

/// What a visual-mode request asks the daemon for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualRequest {
    /// The current layout.
    Snapshot,
    /// Dispatch these events in order, then the layout.
    Input(Vec<InputEvent>),
}

/// A visual frame the daemon answered with, already applied to its base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualLoaded {
    /// The layout and its frame id.
    pub base: VisualBase,
    /// The tab's URL.
    pub url: String,
    /// The tab's title.
    pub title: String,
    /// The element the document has focused.
    pub focus: Option<NodeId>,
    /// Whether the request navigated to a new document.
    pub navigated: bool,
    /// Something to tell the user.
    pub notice: Option<String>,
    /// Cells to scroll into view.
    pub reveal: Option<CellRect>,
    /// Daemon tab summaries after the request.
    pub tabs: Vec<trowser_session_models::TabSummary>,
}

/// Ordering of the visual requests a client sends: one at a time, with input
/// typed meanwhile queued in order.
#[derive(Debug, Clone, Default)]
pub struct VisualSync {
    /// Generation of the latest request, to reject stale answers.
    pub generation: u64,
    /// Whether a request is in flight.
    pub in_flight: bool,
    /// Input typed while a request was in flight, sent next in order.
    pub pending: Vec<InputEvent>,
    /// A fresh layout is wanted once the in-flight request finishes.
    pub refresh: bool,
    /// Visual-mode input may have changed the document since the semantic
    /// page was extracted.
    pub semantic_stale: bool,
}

/// The client's visual page.
#[derive(Debug, Clone)]
pub struct VisualPage {
    /// The latest frame.
    pub base: VisualBase,
    /// Scroll position and focus.
    pub state: HtmlViewState,
    /// Whether keys go to the focused text control.
    pub typing: bool,
    options: HtmlViewOptions,
}

impl VisualPage {
    /// A page showing `base` from its top.
    #[must_use]
    pub fn new(base: VisualBase) -> Self {
        Self {
            base,
            state: HtmlViewState::default(),
            typing: false,
            options: HtmlViewOptions::new(VISUAL_VIEW_KEY),
        }
    }

    /// The snapshot shown.
    #[must_use]
    pub fn snapshot(&self) -> &LayoutSnapshot {
        &self.base.snapshot
    }

    /// Take a new frame. A navigation starts from the top without focus;
    /// otherwise the scroll position is kept (clamped to the new height).
    pub fn update(&mut self, loaded: &VisualLoaded, view_rows: u32) {
        self.base = loaded.base.clone();
        if loaded.navigated {
            self.state = HtmlViewState::default();
            self.typing = false;
        } else {
            self.state.focus = loaded.focus;
            self.state.scroll_row = self
                .state
                .scroll_row
                .min(HtmlViewState::max_scroll(&self.base.snapshot, view_rows));
            if self.focused_role() != Some(FocusRole::Input) {
                self.typing = false;
            }
        }
        if let Some(rect) = loaded.reveal {
            self.state.scroll_to(&self.base.snapshot, view_rows, rect);
        }
    }

    /// Paint the page into `body`.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        let view = HtmlView::new(&self.base.snapshot, &self.state, &self.options);
        let layout = view.layout(
            Constraints::tight(Size::new(body.width, body.height)),
            &mut LayoutCx::new(),
        );
        cx.with_child(
            i32::from(body.x),
            i64::from(body.y),
            LocalRect::new(0, 0, body.width, body.height),
            |cx| view.paint(&layout, cx),
        );
    }

    /// Scroll by `rows` (negative is up).
    pub fn scroll_by(&mut self, view_rows: u32, rows: i64) {
        self.state.scroll_by(&self.base.snapshot, view_rows, rows);
    }

    /// Scroll to the top or the bottom.
    pub fn scroll_to_edge(&mut self, view_rows: u32, bottom: bool) {
        self.state.scroll_row = if bottom {
            HtmlViewState::max_scroll(&self.base.snapshot, view_rows)
        } else {
            0
        };
    }

    /// The role of the focused element.
    #[must_use]
    pub fn focused_role(&self) -> Option<FocusRole> {
        let focus = self.state.focus?;
        self.base
            .snapshot
            .focusables
            .iter()
            .find(|target| target.node == focus)
            .map(|target| target.role)
    }

    /// Move focus to the next (or previous) target and scroll to it. Returns
    /// the event that focuses it in the document.
    pub fn focus_next(&mut self, view_rows: u32, backwards: bool) -> Option<InputEvent> {
        let node = self
            .state
            .focus_next(&self.base.snapshot, view_rows, backwards)?;
        self.typing = self.focused_role() == Some(FocusRole::Input);
        Some(InputEvent::Focus { node: Some(node) })
    }

    /// The document input for a click at terminal cell `at` inside `body`.
    #[must_use]
    pub fn click_at(&self, body: Rect, at: Point) -> Option<InputEvent> {
        if !body.contains(at) {
            return None;
        }
        let local = Point::new(at.x - body.x, at.y - body.y);
        Some(InputEvent::Click {
            point: self.state.document_point(local),
        })
    }

    /// The href of the link under terminal cell `at`, if any.
    #[must_use]
    pub fn link_at(&self, body: Rect, at: Point) -> Option<&str> {
        if !body.contains(at) {
            return None;
        }
        let point = self
            .state
            .document_point(Point::new(at.x - body.x, at.y - body.y));
        self.base
            .snapshot
            .links
            .iter()
            .find(|link| {
                link.rects.iter().any(|rect| {
                    rect.rows().contains(&point.row)
                        && (rect.col..rect.col + rect.width).contains(&point.col)
                })
            })
            .map(|link| link.href.as_str())
    }

    /// Scroll to the next (or previous) row after the view's top containing
    /// `query` (lower-case), wrapping around. Returns whether it was found.
    pub fn find(&mut self, query: &str, view_rows: u32, backwards: bool) -> bool {
        let mut rows = self
            .base
            .snapshot
            .runs
            .iter()
            .filter(|run| run.text.to_lowercase().contains(query))
            .map(|run| run.origin.row)
            .collect::<Vec<_>>();
        rows.sort_unstable();
        rows.dedup();
        let top = self.state.scroll_row;
        let target = if backwards {
            rows.iter()
                .rev()
                .find(|&&row| row < top)
                .or_else(|| rows.last())
        } else {
            rows.iter().find(|&&row| row > top).or_else(|| rows.first())
        };
        let Some(&row) = target else {
            return false;
        };
        self.state.scroll_row = row.min(HtmlViewState::max_scroll(&self.base.snapshot, view_rows));
        true
    }
}

/// The DOM key value a terminal key stroke types into a focused control, or
/// `None` for strokes the document does not take (Escape and Tab leave the
/// control; function keys are not forwarded).
#[must_use]
pub fn dom_key(stroke: KeyStroke) -> Option<InputEvent> {
    let key = match stroke.key {
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Space => " ".to_string(),
        KeyCode::Enter => "Enter".to_string(),
        KeyCode::Backspace => "Backspace".to_string(),
        KeyCode::Delete => "Delete".to_string(),
        KeyCode::Up => "ArrowUp".to_string(),
        KeyCode::Down => "ArrowDown".to_string(),
        KeyCode::Left => "ArrowLeft".to_string(),
        KeyCode::Right => "ArrowRight".to_string(),
        KeyCode::Home => "Home".to_string(),
        KeyCode::End => "End".to_string(),
        KeyCode::PageUp => "PageUp".to_string(),
        KeyCode::PageDown => "PageDown".to_string(),
        KeyCode::Escape | KeyCode::Tab | KeyCode::Insert | KeyCode::F(_) => return None,
    };
    Some(InputEvent::Key {
        key,
        modifiers: Modifiers {
            shift: stroke.modifiers.shift,
            ctrl: stroke.modifiers.ctrl,
            alt: stroke.modifiers.alt,
            meta: stroke.modifiers.meta || stroke.modifiers.super_key,
        },
    })
}

#[cfg(test)]
mod tests {
    use bmux_html_models::InputEvent;
    use bmux_keyboard::{KeyCode, KeyStroke};

    use super::dom_key;

    #[test]
    fn key_strokes_map_to_dom_key_values() {
        let key = |code| dom_key(KeyStroke::simple(code));
        assert!(matches!(key(KeyCode::Char('a')), Some(InputEvent::Key { key, .. }) if key == "a"));
        assert!(
            matches!(key(KeyCode::Left), Some(InputEvent::Key { key, .. }) if key == "ArrowLeft")
        );
        assert!(matches!(key(KeyCode::Space), Some(InputEvent::Key { key, .. }) if key == " "));
        assert_eq!(key(KeyCode::Escape), None);
        assert_eq!(key(KeyCode::Tab), None);
    }
}
