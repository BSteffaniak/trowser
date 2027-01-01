//! Visual page mode: a native tab's cell layout painted with
//! `bmux_html_view`.
//!
//! The daemon owns the document and sends its [`LayoutSnapshot`]; this module
//! holds the client's copy with the caller-owned view state (scroll position
//! and focus) and turns terminal input into document input.

use std::sync::Arc;

use std::collections::{BTreeMap, BTreeSet};

use bmux_html_models::{
    CellPixels, CellPoint, CellRect, FocusRole, InputEvent, IslandId, LayoutSnapshot, Modifiers,
    NodeId, RasterImage, ScrollContainer,
};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui_components::scrollbar::{Scrollbar, ScrollbarPolicy, ScrollbarState, ScrollbarStyles};

use crate::theme::DocumentTheme;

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
    /// Scroll the page's panes to a hidden match of the search query, then
    /// the layout.
    RevealMatch(MatchKey),
}

/// Which match of the search query: its block and byte range there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchKey {
    /// The block whose text matched.
    pub context: NodeId,
    /// Byte range of the match in the block's text.
    pub source: std::ops::Range<u32>,
}

/// One island's pixels in a frame the daemon sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IslandPixels {
    /// The island.
    pub island: IslandId,
    /// Content hash of its pixels.
    pub hash: u64,
    /// The pixels, or `None` when the client already holds `hash`.
    pub pixels: Option<RasterImage>,
}

/// The islands a visual request asks the daemon to draw.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RasterWant {
    /// Islands in view.
    pub want: Vec<IslandId>,
    /// Content hashes of the pixels the client holds.
    pub held: Vec<u64>,
}

/// One match of the search query in the visual page, found by the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageMatch {
    /// The cells it covers, one rectangle per row, in document cells (for a
    /// hidden match, where it shows once its panes scroll to it).
    pub rects: Vec<CellRect>,
    /// Which match it is.
    pub key: MatchKey,
    /// It is inside a scroll pane that has scrolled it away or clips it:
    /// selecting it asks the daemon to scroll the pane
    /// ([`VisualRequest::RevealMatch`]).
    pub hidden: bool,
}

impl PageMatch {
    /// The first row it covers.
    #[must_use]
    pub fn row(&self) -> u32 {
        self.rects.iter().map(|rect| rect.row).min().unwrap_or(0)
    }
}

/// A visual frame the daemon answered with, already applied to its base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualLoaded {
    /// The tab it shows.
    pub tab: trowser_session_models::TabId,
    /// The layout and its frame id.
    pub base: VisualBase,
    /// Rows the frame moved from the frame it was built against.
    pub shift: Option<FrameShift>,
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
    /// Scrolling the page's own scroll panes could not take: the view of the
    /// page scrolls by it.
    pub unconsumed_scroll: Option<bmux_html_models::ScrollRequest>,
    /// Matches of the search query sent with the request.
    pub matches: Vec<PageMatch>,
    /// The document has timers scheduled: ask for the next frame after
    /// this long, or once the daemon says so.
    pub wake: Option<std::time::Duration>,
    /// Pixels of the islands the request asked for.
    pub rasters: Vec<IslandPixels>,
    /// Daemon tab summaries after the request.
    pub tabs: Vec<trowser_session_models::TabSummary>,
}

/// Rows a frame moved by whole rows from its base frame (content above them
/// grew or shrank): the lines already on screen shift instead of being drawn
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameShift {
    /// The frame it moved from.
    pub base: u64,
    /// The rows that moved, where they are now.
    pub rows: std::ops::Range<u32>,
    /// How far they moved down (up when negative).
    pub by: i32,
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
    /// The document row at the top of the view that the daemon was told last: pages hear that
    /// they are scrolled, and load what comes into view.
    pub told_row: Option<u32>,
    /// A fresh layout is wanted once the in-flight request finishes.
    pub refresh: bool,
    /// Visual-mode input may have changed the document since the semantic
    /// page was extracted.
    pub semantic_stale: bool,
    /// A query to jump to the first match of (below the view) once a frame
    /// carrying its matches arrives.
    pub find_jump: Option<String>,
    /// The find query the in-flight request carries.
    pub in_flight_find: Option<String>,
    /// Islands whose pixels were asked for since the last navigation, so
    /// islands the daemon cannot draw are not asked for again and again.
    pub raster_asked: BTreeSet<IslandId>,
    /// A hidden match to scroll the page's panes to once the in-flight
    /// request finishes.
    pub pending_reveal: Option<MatchKey>,
}

/// The client's visual page.
#[derive(Debug, Clone)]
pub struct VisualPage {
    /// The latest frame.
    pub base: VisualBase,
    /// How the latest frame moved rows of the one before.
    pub shift: Option<FrameShift>,
    /// Scroll position and focus.
    pub state: HtmlViewState,
    /// Whether keys go to the focused text control.
    pub typing: bool,
    /// A focus step was sent: start typing when it lands on a text control.
    pub stepping: bool,
    /// Matches of the search query, in document order.
    pub matches: Vec<PageMatch>,
    /// The current match.
    pub current_match: Option<usize>,
    /// Island pixels, by island.
    pub rasters: BTreeMap<IslandId, RasterImage>,
    /// The content hash of each island's pixels.
    pub raster_hashes: BTreeMap<IslandId, u64>,
    options: HtmlViewOptions,
}

impl VisualPage {
    /// A page showing `base` from its top.
    #[must_use]
    pub fn new(base: VisualBase) -> Self {
        Self {
            base,
            shift: None,
            state: HtmlViewState::default(),
            typing: false,
            stepping: false,
            matches: Vec::new(),
            current_match: None,
            rasters: BTreeMap::new(),
            raster_hashes: BTreeMap::new(),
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
        self.shift.clone_from(&loaded.shift);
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
            } else if self.stepping {
                self.typing = true;
            }
        }
        self.stepping = false;
        if loaded.navigated {
            self.current_match = None;
        }
        self.set_matches(loaded.matches.clone());
        self.take_rasters(&loaded.rasters);
        if let Some(request) = loaded.unconsumed_scroll {
            self.state
                .scroll_request(&self.base.snapshot, view_rows, request);
        }
        if let Some(rect) = loaded.reveal {
            self.state.scroll_to(&self.base.snapshot, view_rows, rect);
        }
    }

    /// Whether the page scrolls panes of its own (`overflow: auto` boxes, or
    /// a page whose `<body>` is the scroller), so scrolling must go to the
    /// document rather than move this view.
    #[must_use]
    pub fn scrolls_itself(&self) -> bool {
        self.base
            .snapshot
            .scroll_containers
            .iter()
            .any(|pane| pane.scrolls_y || pane.scrolls_x)
    }

    /// A document cell in the middle of the visible part of the page's main
    /// pane: the largest pane in view that scrolls vertically. Scrolling
    /// there to the start or the end moves that pane (and, past its ends,
    /// its ancestors), never another pane such as a sidebar.
    #[must_use]
    pub fn main_pane_point(&self, view_rows: u32) -> Option<CellPoint> {
        let top = self.state.scroll_row;
        let bottom = top.saturating_add(view_rows);
        self.base
            .snapshot
            .scroll_containers
            .iter()
            .filter(|pane| pane.scrolls_y && pane.extent.row > pane.rect.height)
            .filter_map(|pane| {
                let rect = pane.clip.map_or(Some(pane.rect), |clip| {
                    let row = pane.rect.row.max(clip.row);
                    let end = pane.rect.bottom().min(clip.bottom());
                    (end > row)
                        .then(|| CellRect::new(pane.rect.col, row, pane.rect.width, end - row))
                })?;
                let first = rect.row.max(top);
                let last = rect.bottom().min(bottom);
                (last > first && rect.width > 0).then(|| {
                    let area = u64::from(rect.width) * u64::from(last - first);
                    (
                        area,
                        CellPoint::new(rect.col + rect.width / 2, first + (last - first) / 2),
                    )
                })
            })
            .max_by_key(|(area, _)| *area)
            .map(|(_, point)| point)
    }

    /// The document cell under terminal cell `at` inside `body`.
    #[must_use]
    pub fn document_point_at(&self, body: Rect, at: Point) -> Option<bmux_html_models::CellPoint> {
        let body = content_area(body);
        if !body.contains(at) {
            return None;
        }
        let local = Point::new(at.x - body.x, at.y - body.y);
        Some(self.state.document_point(local))
    }

    /// Paint the page into `body`: the page in [`content_area`], and a
    /// scrollbar with the search matches marked in the column right of it.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, body: Rect, theme: &DocumentTheme) {
        let content = content_area(body);
        let view = HtmlView::new(&self.base.snapshot, &self.state, &self.options)
            .with_rasters(&self.rasters);
        let layout = view.layout(
            Constraints::tight(Size::new(content.width, content.height)),
            &mut LayoutCx::new(),
        );
        cx.with_child(
            i32::from(content.x),
            i64::from(content.y),
            LocalRect::new(0, 0, content.width, content.height),
            |cx| {
                view.paint(&layout, cx);
                self.paint_pane_scrollbars(cx, content);
                self.paint_matches(cx, content, theme);
            },
        );
        if content.width < body.width {
            let gutter = Rect::new(content.right(), body.y, 1, body.height);
            self.paint_scrollbar(cx, gutter, theme);
        }
    }

    /// A slim scrollbar in the right column of each visible scroll container
    /// that overflows vertically (view-local coordinates).
    fn paint_pane_scrollbars(&self, cx: &mut PaintCx<'_, '_>, content: Rect) {
        let top = i64::from(self.state.scroll_row);
        let view_rows = i64::from(content.height);
        for container in &self.base.snapshot.scroll_containers {
            let Some((gutter, state)) = container_scrollbar(container, top, view_rows) else {
                continue;
            };
            if gutter.x >= content.width {
                continue;
            }
            Scrollbar::new()
                .policy(ScrollbarPolicy::bare())
                .styles(ScrollbarStyles::new())
                .paint(gutter, &state, cx);
        }
    }

    /// Restyle the visible match cells (view-local coordinates).
    fn paint_matches(&self, cx: &mut PaintCx<'_, '_>, content: Rect, theme: &DocumentTheme) {
        let top = self.state.scroll_row;
        let bottom = top.saturating_add(u32::from(content.height));
        for (index, found) in self.matches.iter().enumerate() {
            // A hidden match's cells show other content until its pane scrolls.
            if found.hidden {
                continue;
            }
            let style = if Some(index) == self.current_match {
                theme.search_current
            } else {
                theme.search_match
            };
            for rect in &found.rects {
                if rect.row < top || rect.row >= bottom || rect.width == 0 {
                    continue;
                }
                cx.restyle(
                    LocalRect::new(
                        i32::try_from(rect.col).unwrap_or(i32::MAX),
                        i64::from(rect.row - top),
                        u16::try_from(rect.width).unwrap_or(u16::MAX),
                        1,
                    ),
                    style,
                );
            }
        }
    }

    /// The scrollbar in `gutter` (terminal cells), with a mark per match row.
    fn paint_scrollbar(&self, cx: &mut PaintCx<'_, '_>, gutter: Rect, theme: &DocumentTheme) {
        let snapshot = &self.base.snapshot;
        let view_rows = u32::from(gutter.height);
        if snapshot.rows <= view_rows || gutter.height == 0 {
            return;
        }
        // The scrollbar model counts in u16; scale tall documents down.
        let scale = snapshot.rows.div_ceil(u32::from(u16::MAX)).max(1);
        let cells = |rows: u32| u16::try_from(rows / scale).unwrap_or(u16::MAX);
        let mut state = ScrollbarState::new(cells(snapshot.rows), cells(view_rows).max(1))
            .offset(cells(self.state.scroll_row));
        state.normalize();
        Scrollbar::new()
            .policy(ScrollbarPolicy::bare())
            .styles(ScrollbarStyles::new())
            .paint(gutter, &state, cx);
        let track = u64::from(gutter.height);
        let total = u64::from(snapshot.rows);
        for (index, found) in self.matches.iter().enumerate() {
            let cell = (u64::from(found.row()) * track / total).min(track - 1);
            let style = if Some(index) == self.current_match {
                theme.search_current
            } else {
                theme.search_match
            };
            cx.restyle(
                LocalRect::new(
                    i32::from(gutter.x),
                    i64::from(gutter.y) + i64::try_from(cell).unwrap_or(0),
                    1,
                    1,
                ),
                style,
            );
        }
    }

    /// Whether the terminal can show island pixels; without graphics,
    /// islands show their alt text, caption or a labelled box.
    pub const fn set_graphics(&mut self, graphics: bool) {
        self.options.graphics = graphics;
    }

    /// Take the island pixels of a new frame: new pixels, or pixels already
    /// held under the same content hash. Islands no longer in the snapshot
    /// are dropped.
    fn take_rasters(&mut self, rasters: &[IslandPixels]) {
        for raster in rasters {
            let image = raster.pixels.clone().or_else(|| {
                self.raster_hashes
                    .iter()
                    .find(|(_, hash)| **hash == raster.hash)
                    .and_then(|(island, _)| self.rasters.get(island).cloned())
            });
            if let Some(image) = image {
                self.rasters.insert(raster.island, image);
                self.raster_hashes.insert(raster.island, raster.hash);
            }
        }
        let islands = self
            .base
            .snapshot
            .islands
            .iter()
            .map(|island| island.id)
            .collect::<BTreeSet<_>>();
        self.rasters.retain(|island, _| islands.contains(island));
        self.raster_hashes
            .retain(|island, _| islands.contains(island));
    }

    /// The islands in view that the engine draws (`view_rows` tall).
    #[must_use]
    pub fn visible_islands(&self, view_rows: u32) -> Vec<IslandId> {
        let cell = self
            .base
            .snapshot
            .viewport
            .map_or(CellPixels::DEFAULT, |viewport| viewport.cell_px);
        HtmlView::visible_islands(&self.base.snapshot, &self.state, view_rows, cell)
            .into_iter()
            .map(|request| request.id)
            .collect()
    }

    /// What a request should ask the daemon to draw: the islands in view,
    /// and the hashes of the pixels held. `None` without graphics.
    #[must_use]
    pub fn raster_want(&self, view_rows: u32) -> Option<RasterWant> {
        if !self.options.graphics {
            return None;
        }
        let mut held = self.raster_hashes.values().copied().collect::<Vec<_>>();
        held.sort_unstable();
        held.dedup();
        Some(RasterWant {
            want: self.visible_islands(view_rows),
            held,
        })
    }

    /// Islands in view without pixels yet (empty without graphics).
    #[must_use]
    pub fn missing_rasters(&self, view_rows: u32) -> Vec<IslandId> {
        if !self.options.graphics {
            return Vec::new();
        }
        self.visible_islands(view_rows)
            .into_iter()
            .filter(|island| !self.rasters.contains_key(island))
            .collect()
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

    /// The event that moves focus to the next (or previous) target in tab
    /// order. The document picks it anywhere on the page (the frame lists only
    /// the targets its scroll panes show), scrolls its panes to it and says
    /// where it is ([`VisualLoaded::reveal`]) for this view to scroll to.
    pub const fn focus_next(&mut self, backwards: bool) -> InputEvent {
        self.stepping = true;
        InputEvent::FocusStep { backwards }
    }

    /// The document input for a click at terminal cell `at` inside `body`.
    #[must_use]
    pub fn click_at(&self, body: Rect, at: Point) -> Option<InputEvent> {
        let body = content_area(body);
        if !body.contains(at) {
            return None;
        }
        let local = Point::new(at.x - body.x, at.y - body.y);
        Some(InputEvent::Click {
            point: self.state.document_point(local),
        })
    }

    /// The links and focus targets visible in `body`, each with the
    /// terminal cell its hint label goes on (its first visible cell), top
    /// to bottom. Links are taken from the snapshot's link regions as well,
    /// for links that are not focus targets.
    #[must_use]
    pub fn hint_targets(&self, body: Rect) -> Vec<(NodeId, Point)> {
        let content = content_area(body);
        let snapshot = &self.base.snapshot;
        let top = self.state.scroll_row;
        let bottom = top.saturating_add(u32::from(content.height));
        let visible = |rect: &CellRect| -> Option<Point> {
            if rect.width == 0 || rect.bottom() <= top || rect.row >= bottom {
                return None;
            }
            let col = u16::try_from(rect.col).ok()?;
            if col >= content.width {
                return None;
            }
            let row = u16::try_from(rect.row.max(top) - top).ok()?;
            Some(Point::new(content.x + col, content.y + row))
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut targets = Vec::new();
        for focusable in &snapshot.focusables {
            if let Some(at) = visible(&focusable.rect)
                && seen.insert(focusable.node)
            {
                targets.push((focusable.node, at));
            }
        }
        for link in &snapshot.links {
            if seen.contains(&link.node) {
                continue;
            }
            if let Some(at) = link.rects.iter().find_map(&visible) {
                seen.insert(link.node);
                targets.push((link.node, at));
            }
        }
        targets.sort_by_key(|(_, at)| (at.y, at.x));
        targets
    }

    /// The href of the link element `node`, when it is one.
    #[must_use]
    pub fn link_href(&self, node: NodeId) -> Option<&str> {
        self.base
            .snapshot
            .links
            .iter()
            .find(|link| link.node == node)
            .map(|link| &*link.href)
    }

    /// The href of the link under terminal cell `at`, if any.
    #[must_use]
    pub fn link_at(&self, body: Rect, at: Point) -> Option<&str> {
        let body = content_area(body);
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
            .map(|link| &*link.href)
    }

    /// Take the matches of a new frame. The current match is kept when it
    /// still exists.
    pub fn set_matches(&mut self, matches: Vec<PageMatch>) {
        if self
            .current_match
            .is_some_and(|index| index >= matches.len())
        {
            self.current_match = None;
        }
        self.matches = matches;
    }

    /// Forget the search.
    pub fn clear_matches(&mut self) {
        self.matches.clear();
        self.current_match = None;
    }

    /// Select the next (or previous) match and scroll it into view, wrapping
    /// around. Without a current match the search starts at the view's top
    /// (`from_view`: a match on the top row counts). Returns the selected
    /// match's index. A hidden match is not scrolled to: its pane must scroll
    /// first ([`Self::hidden_selection`]).
    pub fn select_match(
        &mut self,
        view_rows: u32,
        backwards: bool,
        from_view: bool,
    ) -> Option<usize> {
        let count = self.matches.len();
        if count == 0 {
            self.current_match = None;
            return None;
        }
        let index = match self.current_match {
            Some(index) if backwards => (index + count - 1) % count,
            Some(index) => (index + 1) % count,
            None => {
                let top = self.state.scroll_row;
                if backwards {
                    self.matches
                        .iter()
                        .rposition(|found| found.row() < top)
                        .unwrap_or(count - 1)
                } else {
                    self.matches
                        .iter()
                        .position(|found| {
                            let row = found.row();
                            row > top || (from_view && row == top)
                        })
                        .unwrap_or(0)
                }
            }
        };
        self.current_match = Some(index);
        if !self.matches[index].hidden
            && let Some(rect) = self.matches[index].rects.first().copied()
        {
            self.state.scroll_to(&self.base.snapshot, view_rows, rect);
        }
        Some(index)
    }

    /// The selected match when it is hidden in a scroll pane, for the daemon
    /// to scroll the pane to it.
    #[must_use]
    pub fn hidden_selection(&self) -> Option<MatchKey> {
        self.current_match
            .and_then(|index| self.matches.get(index))
            .filter(|found| found.hidden)
            .map(|found| found.key.clone())
    }
}

/// What the visual body showed in the last painted frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisualView {
    frame: u64,
    scroll_row: u32,
    body: Rect,
}

/// Reports visual-page scrolling to BMUX, so a presenter with scroll-region
/// acceleration moves the rows already on screen (a terminal scroll inside
/// the body) instead of repainting the whole page.
///
/// A hint is given only when the same frame is shown in the same body at a
/// different scroll position by less than the body's height. A wrong hint
/// costs bytes, never correctness: BMUX diffs the remaining cells (the
/// scrollbar thumb, rows the scroll exposed) against the scrolled screen.
#[derive(Debug, Clone, Default)]
pub struct VisualScrollTracker {
    last: Option<VisualView>,
}

impl VisualScrollTracker {
    /// A tracker that has seen no frame yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: None }
    }

    /// Record the visual page painted into `body` and hint the scroll since
    /// the last frame.
    pub fn hint(&mut self, cx: &mut PaintCx<'_, '_>, page: &VisualPage, body: Rect) {
        let view = VisualView {
            frame: page.base.frame,
            scroll_row: page.state.scroll_row,
            body,
        };
        let Some(last) = self.last.replace(view) else {
            return;
        };
        if last.body != body {
            return;
        }
        if last.frame != view.frame {
            // A new frame that moved rows of the one on screen.
            if last.scroll_row == view.scroll_row
                && let Some(shift) = page.shift.as_ref().filter(|shift| shift.base == last.frame)
                && let Some((area, rows)) = shift_region(shift, view.scroll_row, body)
            {
                cx.hint_scroll(LocalRect::terminal(area), rows);
            }
            return;
        }
        if last.scroll_row == view.scroll_row {
            return;
        }
        let rows = i64::from(view.scroll_row) - i64::from(last.scroll_row);
        if rows.unsigned_abs() < u64::from(body.height) {
            cx.hint_scroll(LocalRect::terminal(body), rows);
        }
    }

    /// Forget the last frame (the body showed something else).
    pub const fn reset(&mut self) {
        self.last = None;
    }
}

/// The part of `body` (showing the page from document row `top`) whose lines
/// `shift` moves, and the scroll that moves them (positive: up).
fn shift_region(shift: &FrameShift, top: u32, body: Rect) -> Option<(Rect, i64)> {
    // The rows the moved lines span, before and after.
    let start = i64::from(shift.rows.start).min(i64::from(shift.rows.start) - i64::from(shift.by));
    let end = i64::from(shift.rows.end).max(i64::from(shift.rows.end) - i64::from(shift.by));
    let (top, bottom) = (i64::from(top), i64::from(top) + i64::from(body.height));
    let (start, end) = (start.max(top), end.min(bottom));
    let height = end - start;
    if height <= i64::from(shift.by.unsigned_abs()) {
        return None;
    }
    let y = body.y.checked_add(u16::try_from(start - top).ok()?)?;
    let area = Rect::new(body.x, y, body.width, u16::try_from(height).ok()?);
    Some((area, -i64::from(shift.by)))
}

/// The part of the visual body the page is painted in: all but the
/// rightmost column, which holds the scrollbar.
#[must_use]
pub const fn content_area(body: Rect) -> Rect {
    if body.width > 1 {
        Rect::new(body.x, body.y, body.width - 1, body.height)
    } else {
        body
    }
}

/// The view-local gutter and scrollbar state of `container` when it
/// overflows vertically and part of it is in a view of `view_rows` rows from
/// document row `top`.
fn container_scrollbar(
    container: &ScrollContainer,
    top: i64,
    view_rows: i64,
) -> Option<(Rect, ScrollbarState)> {
    let rect = container.rect;
    if !container.scrolls_y || container.extent.row <= rect.height || rect.width < 2 {
        return None;
    }
    let visible = container.clip.map_or(Some(rect), |clip| {
        let row = rect.row.max(clip.row);
        let bottom = rect.bottom().min(clip.bottom());
        (bottom > row).then(|| CellRect::new(rect.col, row, rect.width, bottom - row))
    })?;
    let first = i64::from(visible.row).max(top);
    let last = i64::from(visible.bottom()).min(top + view_rows);
    if last <= first {
        return None;
    }
    let col = u16::try_from(rect.col + rect.width - 1).ok()?;
    let gutter = Rect::new(
        col,
        u16::try_from(first - top).ok()?,
        1,
        u16::try_from(last - first).ok()?,
    );
    let scale = container.extent.row.div_ceil(u32::from(u16::MAX)).max(1);
    let cells = |rows: u32| u16::try_from(rows / scale).unwrap_or(u16::MAX);
    let mut state = ScrollbarState::new(cells(container.extent.row), cells(rect.height).max(1))
        .offset(cells(container.offset.row));
    state.normalize();
    Some((gutter, state))
}

/// The DOM key value a terminal key stroke types into a focused control, or
/// `None` for strokes the document does not take (Tab leaves the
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
        KeyCode::Escape => "Escape".to_string(),
        KeyCode::Tab | KeyCode::Insert | KeyCode::F(_) => return None,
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

/// Printed pages stacked into one snapshot for print preview.
///
/// Each page sits below the previous one with `gap` empty rows between them, under a
/// one-band index (the preview is read, not edited, so its bands need no finer split).
#[must_use]
pub fn stack_pages(pages: &[LayoutSnapshot], gap: u32) -> LayoutSnapshot {
    use bmux_html_models::Band;

    let shift = |rect: &mut CellRect, by: u32| rect.row += by;
    let mut out = LayoutSnapshot {
        title: pages.first().and_then(|page| page.title.clone()),
        ..LayoutSnapshot::default()
    };
    let mut top = 0;
    for (index, page) in pages.iter().enumerate() {
        if index > 0 {
            top += gap;
        }
        out.cols = out.cols.max(page.cols);
        for item in &page.boxes {
            let mut item = item.clone();
            shift(&mut item.rect, top);
            if let Some(clip) = &mut item.clip {
                shift(clip, top);
            }
            out.boxes.push(item);
        }
        for rule in &page.rules {
            let mut rule = *rule;
            rule.start.row += top;
            if let Some(clip) = &mut rule.clip {
                shift(clip, top);
            }
            out.rules.push(rule);
        }
        for run in &page.runs {
            let mut run = run.clone();
            run.origin.row += top;
            run.link = None;
            if let Some(clip) = &mut run.clip {
                shift(clip, top);
            }
            out.runs.push(run);
        }
        top += page.rows;
    }
    out.rows = top.max(1);
    let all = |len: usize| (0..u32::try_from(len).unwrap_or(u32::MAX)).collect();
    out.bands = vec![Band {
        rows: 0..out.rows,
        boxes: all(out.boxes.len()),
        rules: all(out.rules.len()),
        runs: all(out.runs.len()),
        islands: Vec::new(),
        signature: u64::from(out.rows) ^ (out.runs.len() as u64).rotate_left(17),
    }];
    out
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
        assert!(
            matches!(key(KeyCode::Escape), Some(InputEvent::Key { key, .. }) if key == "Escape")
        );
        assert_eq!(key(KeyCode::Tab), None);
        assert_eq!(key(KeyCode::Tab), None);
    }

    /// Paint `page` through `tracker` and return the scroll hints it gave.
    fn hints_for(
        tracker: &mut super::VisualScrollTracker,
        page: &super::VisualPage,
        body: bmux_tui::geometry::Rect,
    ) -> Vec<(bmux_tui::geometry::Rect, i64)> {
        use bmux_tui::buffer::Buffer;
        use bmux_tui::frame::Frame;
        use bmux_tui::paint::PaintCx;
        let mut buffer = Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, 30, 14));
        let mut frame = Frame::new(&mut buffer);
        {
            let mut cx = PaintCx::new(&mut frame);
            page.paint(&mut cx, body, &crate::theme::DocumentTheme::terminal());
            tracker.hint(&mut cx, page, body);
        }
        frame.scroll_hints().to_vec()
    }

    #[test]
    fn visual_scrolling_hints_terminal_scroll_regions() {
        use std::sync::Arc;

        use bmux_html_models::LayoutSnapshot;
        use bmux_tui::geometry::Rect;

        let snapshot = Arc::new(LayoutSnapshot {
            cols: 29,
            rows: 60,
            ..LayoutSnapshot::default()
        });
        let mut page = super::VisualPage::new(super::VisualBase {
            frame: 1,
            snapshot: Arc::clone(&snapshot),
        });
        let body = Rect::new(0, 1, 30, 10);
        let mut tracker = super::VisualScrollTracker::new();
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
        page.scroll_by(10, 3);
        assert_eq!(hints_for(&mut tracker, &page, body), vec![(body, 3)]);
        page.scroll_by(10, -1);
        assert_eq!(hints_for(&mut tracker, &page, body), vec![(body, -1)]);
        // No scroll, a jump of a whole view, or a new frame: no hint.
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
        page.scroll_by(10, 20);
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
        page.base.frame = 2;
        page.scroll_by(10, 1);
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
        // After the body showed something else, the next frame starts over.
        tracker.reset();
        page.scroll_by(10, 1);
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
    }

    #[test]
    fn frames_that_move_rows_hint_terminal_scroll_regions() {
        use std::sync::Arc;

        use bmux_html_models::LayoutSnapshot;
        use bmux_tui::geometry::Rect;

        let snapshot = Arc::new(LayoutSnapshot {
            cols: 29,
            rows: 60,
            ..LayoutSnapshot::default()
        });
        let mut page = super::VisualPage::new(super::VisualBase { frame: 1, snapshot });
        let body = Rect::new(0, 1, 30, 10);
        let mut tracker = super::VisualScrollTracker::new();
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
        // The next frame moved rows 6.. down 2 (something grew above them): the
        // lines from view row 4 on shift down.
        page.base.frame = 2;
        page.shift = Some(super::FrameShift {
            base: 1,
            rows: 6..62,
            by: 2,
        });
        assert_eq!(
            hints_for(&mut tracker, &page, body),
            vec![(Rect::new(0, 5, 30, 6), -2)]
        );
        // A shift from another frame than the one on screen hints nothing.
        page.base.frame = 3;
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
        // Rows that moved off the view hint nothing.
        page.base.frame = 4;
        page.shift = Some(super::FrameShift {
            base: 3,
            rows: 40..62,
            by: -1,
        });
        assert_eq!(hints_for(&mut tracker, &page, body), Vec::new());
    }
}
