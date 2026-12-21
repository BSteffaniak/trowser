//! Geometry of the interactive application: the browser chrome's rows and
//! every control in them, shared by painting and input handling.
//!
//! [`BrowserLayout`] splits the terminal into the tab strip, the toolbar, the
//! thin progress edge and the document body; [`ChromeGeometry`] places each
//! control. Both are pure functions of the terminal size and a small
//! [`ChromeModel`], and the renderer and the input router call the same ones,
//! so what is drawn is exactly what is hit.
//!
//! The body never moves for transient UI: the find bar, the status bubble,
//! popups and toasts float over it. Only a resize changes the body, which
//! keeps scrolling (and terminal scroll regions) confined to it.

use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::text_width::display_width;

use crate::RenderMode;

/// Columns the document list reserves at its right edge for its scrollbar.
pub const SCROLLBAR_WIDTH: u16 = 1;

/// Width of document content for a terminal width.
///
/// The list's scrollbar column is always reserved (BMUX's gutter scrollbar),
/// so content does not reflow when it becomes long enough to scroll.
#[must_use]
pub const fn document_width(terminal_width: u16) -> u16 {
    let width = terminal_width.saturating_sub(SCROLLBAR_WIDTH);
    if width == 0 { 1 } else { width }
}

/// Rows of one interactive application frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserLayout {
    /// The whole frame.
    pub area: Rect,
    /// Tab strip row (dropped on very short terminals).
    pub tabs: Option<Rect>,
    /// Toolbar row: navigation buttons, omnibox, mode and menu.
    pub toolbar: Option<Rect>,
    /// Thin row under the toolbar: its edge, and the progress line while a
    /// page loads.
    pub edge: Option<Rect>,
    /// Document body, including its scrollbar column.
    pub body: Rect,
}

impl BrowserLayout {
    /// Lay out `area`. Terminals at least 8 rows tall get every chrome row;
    /// shorter ones drop the edge, then the tab strip, then the toolbar.
    #[must_use]
    pub const fn new(area: Rect) -> Self {
        let rows = if area.height >= 8 {
            3
        } else if area.height >= 5 {
            2
        } else if area.height >= 3 {
            1
        } else {
            0
        };
        let first = Rect::new(area.x, area.y, area.width, 1);
        let second = Rect::new(area.x, area.y.saturating_add(1), area.width, 1);
        let third = Rect::new(area.x, area.y.saturating_add(2), area.width, 1);
        let (tabs, toolbar, edge) = match rows {
            3 => (Some(first), Some(second), Some(third)),
            2 => (Some(first), Some(second), None),
            1 => (None, Some(first), None),
            _ => (None, None, None),
        };
        let body = Rect::new(
            area.x,
            area.y.saturating_add(rows),
            area.width,
            area.height.saturating_sub(rows),
        );
        Self {
            area,
            tabs,
            toolbar,
            edge,
            body,
        }
    }

    /// The layout of a terminal of `size`.
    #[must_use]
    pub const fn for_size(size: Size) -> Self {
        Self::new(Rect::new(0, 0, size.width, size.height))
    }
}

/// Widest tab.
pub const MAX_TAB_WIDTH: u16 = 28;
/// Narrowest tab before the strip scrolls.
pub const MIN_TAB_WIDTH: u16 = 12;
/// Cells of a tab around its title: padding, site glyph and a space, the
/// close button (a space and the glyph) and padding.
pub const TAB_FRAME_WIDTH: u16 = 6;
/// Cells of a toolbar button.
pub const BUTTON_WIDTH: u16 = 3;
/// Width of the find bar panel, border included.
pub const FIND_BAR_WIDTH: u16 = 48;
/// Width of the menu popup, border included.
pub const MENU_WIDTH: u16 = 34;
/// Most suggestion rows under the omnibox.
pub const MAX_SUGGESTION_ROWS: u16 = 8;

/// Inputs of the chrome geometry besides the terminal size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChromeModel {
    /// Open tabs.
    pub tab_count: usize,
    /// The active tab.
    pub active_tab: Option<usize>,
    /// The engine badge label, when the active tab has one.
    pub engine: Option<&'static str>,
    /// Whether the find bar is open.
    pub find_open: bool,
    /// Suggestion rows under the omnibox (0 when none are shown).
    pub suggestions: usize,
    /// Rows of the open menu.
    pub menu_items: Option<usize>,
    /// Width of the status bubble text, when one is shown.
    pub bubble: Option<u16>,
}

/// One visible tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabSlot {
    /// Index into the tab list.
    pub index: usize,
    /// The whole tab.
    pub rect: Rect,
    /// Its close button (the last three cells).
    pub close: Rect,
}

/// Geometry of the tab strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabStrip {
    /// Visible tabs, left to right.
    pub slots: Vec<TabSlot>,
    /// Width of every tab.
    pub tab_width: u16,
    /// Indicator of tabs hidden to the left.
    pub more_left: Option<Rect>,
    /// Indicator of tabs hidden to the right.
    pub more_right: Option<Rect>,
    /// The new-tab button.
    pub new_tab: Option<Rect>,
}

impl TabStrip {
    /// Width of a tab's title.
    #[must_use]
    pub const fn title_width(&self) -> u16 {
        self.tab_width.saturating_sub(TAB_FRAME_WIDTH)
    }
}

/// The render mode control at the toolbar's right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeControl {
    /// Every mode as a segment; clicking one selects it.
    Segmented([(RenderMode, Rect); 3]),
    /// The current mode's label; clicking cycles.
    Label(Rect),
    /// The current mode's glyph; clicking cycles.
    Glyph(Rect),
}

impl ModeControl {
    /// The render modes in segment order.
    pub const MODES: [RenderMode; 3] = [RenderMode::Visual, RenderMode::Reader, RenderMode::Page];

    /// Segment label of a mode.
    #[must_use]
    pub const fn segment_label(mode: RenderMode) -> &'static str {
        match mode {
            RenderMode::Visual => " Visual ",
            RenderMode::Reader => " Reader ",
            RenderMode::Page => " Page ",
        }
    }

    /// The whole control.
    #[must_use]
    pub const fn rect(&self) -> Rect {
        match self {
            Self::Segmented(segments) => {
                let first = segments[0].1;
                let last = segments[2].1;
                Rect::new(first.x, first.y, last.right() - first.x, 1)
            }
            Self::Label(rect) | Self::Glyph(rect) => *rect,
        }
    }
}

/// Geometry of the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toolbar {
    /// Back button.
    pub back: Rect,
    /// Forward button.
    pub forward: Rect,
    /// Reload / stop button.
    pub reload: Rect,
    /// The omnibox pill, rounded caps included.
    pub omnibox: Rect,
    /// The security or search glyph at the omnibox's left.
    pub omnibox_icon: Rect,
    /// The omnibox's text area after its glyph, inside its caps.
    pub omnibox_text: Rect,
    /// Render mode control.
    pub mode: Option<ModeControl>,
    /// Engine badge.
    pub engine: Option<Rect>,
    /// Menu button.
    pub menu: Rect,
}

/// Geometry of the floating find bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindBar {
    /// The panel, border included.
    pub panel: Rect,
    /// Query input.
    pub input: Rect,
    /// Match count (`3/17`).
    pub count: Rect,
    /// Previous match button.
    pub previous: Rect,
    /// Next match button.
    pub next: Rect,
    /// Close button.
    pub close: Rect,
}

/// A popup list: its panel and the rows inside its border.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Popup {
    /// The panel, border included.
    pub panel: Rect,
    /// The rows.
    pub rows: Rect,
}

impl Popup {
    /// The row index at `point`.
    #[must_use]
    pub fn row_at(&self, point: Point) -> Option<usize> {
        self.rows
            .contains(point)
            .then(|| usize::from(point.y - self.rows.y))
    }
}

/// What a point of the chrome is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeTarget {
    /// A tab (index into the tab list).
    Tab(usize),
    /// A tab's close button.
    TabClose(usize),
    /// Hidden tabs to the left.
    MoreLeft,
    /// Hidden tabs to the right.
    MoreRight,
    /// The new-tab button.
    NewTab,
    /// Back.
    Back,
    /// Forward.
    Forward,
    /// Reload / stop.
    Reload,
    /// The omnibox.
    Omnibox,
    /// A render mode segment.
    Mode(RenderMode),
    /// The render mode label or glyph (cycles).
    ModeCycle,
    /// The engine badge.
    Engine,
    /// The menu button.
    Menu,
    /// A suggestion row.
    Suggestion(usize),
    /// A menu row.
    MenuItem(usize),
    /// The find bar's input.
    FindInput,
    /// Previous match.
    FindPrevious,
    /// Next match.
    FindNext,
    /// Close the find bar.
    FindClose,
    /// Empty chrome (the strip or toolbar background).
    Background,
}

impl ChromeTarget {
    /// Whether the target reacts to the pointer (hover and press styles).
    #[must_use]
    pub const fn is_control(self) -> bool {
        !matches!(self, Self::Background | Self::Engine)
    }
}

/// Every control of one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeGeometry {
    /// The rows.
    pub layout: BrowserLayout,
    /// Tab strip.
    pub strip: Option<TabStrip>,
    /// Toolbar.
    pub toolbar: Option<Toolbar>,
    /// Find bar.
    pub find: Option<FindBar>,
    /// Suggestions under the omnibox.
    pub suggestions: Option<Popup>,
    /// The open menu.
    pub menu: Option<Popup>,
    /// The status bubble.
    pub bubble: Option<Rect>,
}

impl ChromeGeometry {
    /// Place every control of a terminal of `size`.
    #[must_use]
    pub fn new(size: Size, model: &ChromeModel) -> Self {
        let layout = BrowserLayout::for_size(size);
        let strip = layout.tabs.map(|row| tab_strip(row, model));
        let toolbar = layout.toolbar.map(|row| toolbar(row, model));
        let find = model.find_open.then(|| find_bar(layout.body)).flatten();
        let suggestions = toolbar
            .filter(|_| model.suggestions > 0)
            .and_then(|toolbar| suggestions_popup(layout.area, toolbar.omnibox, model.suggestions));
        let menu = toolbar
            .zip(model.menu_items)
            .and_then(|(toolbar, items)| menu_popup(layout.area, toolbar.menu, items));
        let bubble = model
            .bubble
            .and_then(|width| status_bubble(layout.body, width));
        Self {
            layout,
            strip,
            toolbar,
            find,
            suggestions,
            menu,
            bubble,
        }
    }

    /// The control at `point`, topmost first (popups over the toolbar).
    #[must_use]
    pub fn target_at(&self, point: Point) -> Option<ChromeTarget> {
        if let Some(menu) = &self.menu
            && menu.panel.contains(point)
        {
            return Some(
                menu.row_at(point)
                    .map_or(ChromeTarget::Background, ChromeTarget::MenuItem),
            );
        }
        if let Some(popup) = &self.suggestions
            && popup.panel.contains(point)
        {
            return Some(
                popup
                    .row_at(point)
                    .map_or(ChromeTarget::Background, ChromeTarget::Suggestion),
            );
        }
        if let Some(find) = &self.find
            && find.panel.contains(point)
        {
            let target = [
                (find.close, ChromeTarget::FindClose),
                (find.next, ChromeTarget::FindNext),
                (find.previous, ChromeTarget::FindPrevious),
                (find.input, ChromeTarget::FindInput),
            ]
            .into_iter()
            .find(|(rect, _)| rect.contains(point))
            .map_or(ChromeTarget::Background, |(_, target)| target);
            return Some(target);
        }
        if let Some(strip) = &self.strip
            && self.layout.tabs.is_some_and(|row| row.contains(point))
        {
            return Some(strip_target(strip, point));
        }
        if let Some(toolbar) = &self.toolbar
            && self.layout.toolbar.is_some_and(|row| row.contains(point))
        {
            return Some(toolbar_target(toolbar, point));
        }
        if self.layout.edge.is_some_and(|row| row.contains(point)) {
            return Some(ChromeTarget::Background);
        }
        None
    }
}

fn strip_target(strip: &TabStrip, point: Point) -> ChromeTarget {
    for slot in &strip.slots {
        if slot.close.contains(point) {
            return ChromeTarget::TabClose(slot.index);
        }
        if slot.rect.contains(point) {
            return ChromeTarget::Tab(slot.index);
        }
    }
    [
        (strip.more_left, ChromeTarget::MoreLeft),
        (strip.more_right, ChromeTarget::MoreRight),
        (strip.new_tab, ChromeTarget::NewTab),
    ]
    .into_iter()
    .find(|(rect, _)| rect.is_some_and(|rect| rect.contains(point)))
    .map_or(ChromeTarget::Background, |(_, target)| target)
}

fn toolbar_target(toolbar: &Toolbar, point: Point) -> ChromeTarget {
    let mut targets = vec![
        (toolbar.back, ChromeTarget::Back),
        (toolbar.forward, ChromeTarget::Forward),
        (toolbar.reload, ChromeTarget::Reload),
        (toolbar.omnibox, ChromeTarget::Omnibox),
        (toolbar.menu, ChromeTarget::Menu),
    ];
    if let Some(engine) = toolbar.engine {
        targets.push((engine, ChromeTarget::Engine));
    }
    match toolbar.mode {
        Some(ModeControl::Segmented(segments)) => targets.extend(
            segments
                .into_iter()
                .map(|(mode, rect)| (rect, ChromeTarget::Mode(mode))),
        ),
        Some(ModeControl::Label(rect) | ModeControl::Glyph(rect)) => {
            targets.push((rect, ChromeTarget::ModeCycle));
        }
        None => {}
    }
    targets
        .into_iter()
        .find(|(rect, _)| rect.contains(point))
        .map_or(ChromeTarget::Background, |(_, target)| target)
}

fn width_of(text: &str) -> u16 {
    u16::try_from(display_width(text)).unwrap_or(u16::MAX)
}

fn tab_strip(row: Rect, model: &ChromeModel) -> TabStrip {
    let count = u16::try_from(model.tab_count).unwrap_or(u16::MAX);
    // One cell of padding at the left, the new-tab button and a gap at the
    // right.
    let start = row.x.saturating_add(1);
    let available = row.width.saturating_sub(1 + BUTTON_WIDTH + 1);
    if count == 0 || available < MIN_TAB_WIDTH {
        let new_tab = (row.width > BUTTON_WIDTH).then(|| Rect::new(start, row.y, BUTTON_WIDTH, 1));
        return TabStrip {
            slots: Vec::new(),
            tab_width: 0,
            more_left: None,
            more_right: None,
            new_tab,
        };
    }
    let fitting = (available / count).clamp(MIN_TAB_WIDTH, MAX_TAB_WIDTH);
    let (first, visible, tab_width) = if fitting.saturating_mul(count) <= available {
        (0, count, fitting)
    } else {
        // Scroll: keep the active tab in view between two indicators.
        let visible = (available.saturating_sub(4) / MIN_TAB_WIDTH).max(1);
        let active = u16::try_from(model.active_tab.unwrap_or(0)).unwrap_or(0);
        let first = active
            .saturating_sub(visible / 2)
            .min(count.saturating_sub(visible));
        (first, visible, MIN_TAB_WIDTH)
    };
    let mut x = start;
    let more_left = (first > 0).then(|| {
        let rect = Rect::new(x, row.y, 2, 1);
        x += 2;
        rect
    });
    let slots = (first..first + visible)
        .map(|index| {
            let rect = Rect::new(x, row.y, tab_width, 1);
            x += tab_width;
            TabSlot {
                index: usize::from(index),
                rect,
                close: Rect::new(rect.right().saturating_sub(3), row.y, 3, 1),
            }
        })
        .collect();
    let more_right = (first + visible < count).then(|| {
        let rect = Rect::new(x, row.y, 2, 1);
        x += 2;
        rect
    });
    let new_tab = (x.saturating_add(BUTTON_WIDTH) <= row.right())
        .then(|| Rect::new(x, row.y, BUTTON_WIDTH, 1));
    TabStrip {
        slots,
        tab_width,
        more_left,
        more_right,
        new_tab,
    }
}

fn toolbar(row: Rect, model: &ChromeModel) -> Toolbar {
    let button = |index: u16| {
        Rect::new(
            row.x.saturating_add(1 + index * BUTTON_WIDTH),
            row.y,
            BUTTON_WIDTH,
            1,
        )
    };
    let (back, forward, reload) = (button(0), button(1), button(2));
    let left = reload.right().saturating_add(1);
    let menu = Rect::new(
        row.right().saturating_sub(1 + BUTTON_WIDTH),
        row.y,
        BUTTON_WIDTH,
        1,
    );
    let mut right = menu.x.saturating_sub(1);
    let engine = model.engine.filter(|_| row.width >= 100).map(|label| {
        let width = width_of(label) + 2;
        right = right.saturating_sub(width);
        let rect = Rect::new(right, row.y, width, 1);
        right = right.saturating_sub(1);
        rect
    });
    let mode = if row.width >= 110 {
        let widths = ModeControl::MODES.map(|mode| width_of(ModeControl::segment_label(mode)));
        let total = widths.iter().sum::<u16>();
        let mut x = right.saturating_sub(total);
        right = x.saturating_sub(1);
        Some(ModeControl::Segmented([0, 1, 2].map(|index| {
            let rect = Rect::new(x, row.y, widths[index], 1);
            x += widths[index];
            (ModeControl::MODES[index], rect)
        })))
    } else if row.width >= 80 {
        let width = width_of(" Reader ");
        let rect = Rect::new(right.saturating_sub(width), row.y, width, 1);
        right = rect.x.saturating_sub(1);
        Some(ModeControl::Label(rect))
    } else if row.width >= 40 {
        let rect = Rect::new(right.saturating_sub(BUTTON_WIDTH), row.y, BUTTON_WIDTH, 1);
        right = rect.x.saturating_sub(1);
        Some(ModeControl::Glyph(rect))
    } else {
        None
    };
    let omnibox = Rect::new(left, row.y, right.saturating_sub(left), 1);
    // A rounded cap and a space, the glyph and a space; a space and a cap.
    let omnibox_icon = Rect::new(omnibox.x.saturating_add(2), row.y, 1, 1);
    let omnibox_text = Rect::new(
        omnibox.x.saturating_add(4),
        row.y,
        omnibox.width.saturating_sub(6),
        1,
    );
    Toolbar {
        back,
        forward,
        reload,
        omnibox,
        omnibox_icon,
        omnibox_text,
        mode,
        engine,
        menu,
    }
}

fn find_bar(body: Rect) -> Option<FindBar> {
    // Right-aligned at the top of the body, clear of the scrollbar column.
    let width = FIND_BAR_WIDTH.min(body.width.saturating_sub(2 + SCROLLBAR_WIDTH));
    if width < 28 || body.height < 3 {
        return None;
    }
    let panel = Rect::new(
        body.right().saturating_sub(width + 1 + SCROLLBAR_WIDTH),
        body.y,
        width,
        3,
    );
    let y = panel.y + 1;
    let close = Rect::new(panel.right() - 1 - BUTTON_WIDTH, y, BUTTON_WIDTH, 1);
    let next = Rect::new(close.x - BUTTON_WIDTH, y, BUTTON_WIDTH, 1);
    let previous = Rect::new(next.x - BUTTON_WIDTH, y, BUTTON_WIDTH, 1);
    let count = Rect::new(previous.x - 8, y, 8, 1);
    // A search glyph and a space after the border.
    let input_x = panel.x + 3;
    let input = Rect::new(input_x, y, count.x.saturating_sub(input_x + 1), 1);
    Some(FindBar {
        panel,
        input,
        count,
        previous,
        next,
        close,
    })
}

fn suggestions_popup(area: Rect, omnibox: Rect, rows: usize) -> Option<Popup> {
    let top = omnibox.y + 1;
    let available = area.bottom().saturating_sub(top + 2);
    let rows = u16::try_from(rows)
        .unwrap_or(u16::MAX)
        .min(MAX_SUGGESTION_ROWS)
        .min(available);
    if rows == 0 || omnibox.width < 8 {
        return None;
    }
    let panel = Rect::new(omnibox.x, top, omnibox.width, rows + 2);
    Some(Popup {
        panel,
        rows: Rect::new(panel.x + 1, top + 1, panel.width - 2, rows),
    })
}

fn menu_popup(area: Rect, button: Rect, items: usize) -> Option<Popup> {
    let top = button.y + 1;
    let available = area.bottom().saturating_sub(top + 2);
    let rows = u16::try_from(items).unwrap_or(u16::MAX).min(available);
    let width = MENU_WIDTH.min(area.width);
    if rows == 0 || width < 12 {
        return None;
    }
    let x = button.right().saturating_sub(width).max(area.x);
    let panel = Rect::new(x, top, width, rows + 2);
    Some(Popup {
        panel,
        rows: Rect::new(panel.x + 1, top + 1, width - 2, rows),
    })
}

fn status_bubble(body: Rect, text_width: u16) -> Option<Rect> {
    if body.height < 2 || body.width < 8 {
        return None;
    }
    let width = text_width
        .saturating_add(2)
        .min(body.width.saturating_mul(2) / 3)
        .max(4);
    Some(Rect::new(body.x, body.bottom() - 1, width, 1))
}

#[cfg(test)]
mod tests {
    use bmux_tui::geometry::{Point, Rect, Size};

    use super::{
        BrowserLayout, ChromeGeometry, ChromeModel, ChromeTarget, MIN_TAB_WIDTH, ModeControl,
        document_width,
    };

    /// The sizes the chrome is designed for.
    pub const SIZES: [(u16, u16); 4] = [(160, 50), (100, 30), (80, 24), (60, 20)];

    fn model(tabs: usize) -> ChromeModel {
        ChromeModel {
            tab_count: tabs,
            active_tab: Some(0),
            engine: Some("native"),
            ..ChromeModel::default()
        }
    }

    #[test]
    fn rows_are_tabs_toolbar_edge_then_body() {
        let layout = BrowserLayout::new(Rect::new(0, 0, 80, 24));
        assert_eq!(layout.tabs, Some(Rect::new(0, 0, 80, 1)));
        assert_eq!(layout.toolbar, Some(Rect::new(0, 1, 80, 1)));
        assert_eq!(layout.edge, Some(Rect::new(0, 2, 80, 1)));
        assert_eq!(layout.body, Rect::new(0, 3, 80, 21));
        assert_eq!(document_width(80), 79);
    }

    #[test]
    fn short_terminals_drop_chrome_rows() {
        let layout = BrowserLayout::new(Rect::new(0, 0, 40, 6));
        assert!(layout.edge.is_none());
        assert_eq!(layout.body, Rect::new(0, 2, 40, 4));
        let layout = BrowserLayout::new(Rect::new(0, 0, 40, 3));
        assert!(layout.tabs.is_none());
        assert_eq!(layout.toolbar, Some(Rect::new(0, 0, 40, 1)));
        assert_eq!(BrowserLayout::new(Rect::new(0, 0, 40, 2)).body.height, 2);
    }

    #[test]
    fn controls_never_overlap_and_stay_on_screen_at_every_size() {
        for (width, height) in SIZES {
            for tabs in [1, 3, 30] {
                let geometry = ChromeGeometry::new(Size::new(width, height), &model(tabs));
                let toolbar = geometry.toolbar.expect("toolbar");
                let mut rects = vec![
                    toolbar.back,
                    toolbar.forward,
                    toolbar.reload,
                    toolbar.omnibox,
                    toolbar.menu,
                ];
                rects.extend(toolbar.engine);
                if let Some(mode) = toolbar.mode {
                    rects.push(mode.rect());
                }
                for (index, a) in rects.iter().enumerate() {
                    assert!(a.right() <= width, "{width}x{height}: {a:?} off screen");
                    for b in &rects[index + 1..] {
                        assert!(a.intersection(*b).is_empty(), "{a:?} overlaps {b:?}");
                    }
                }
                assert!(
                    toolbar.omnibox.width >= 20,
                    "{width}: omnibox {:?}",
                    toolbar.omnibox
                );
                let strip = geometry.strip.expect("strip");
                let mut x = 0;
                for slot in &strip.slots {
                    assert!(slot.rect.x >= x && slot.rect.right() <= width);
                    assert!(slot.rect.width >= MIN_TAB_WIDTH);
                    x = slot.rect.right();
                }
                let new_tab = strip.new_tab.expect("new tab button");
                assert!(new_tab.x >= x && new_tab.right() <= width);
                assert!(
                    strip.slots.iter().any(|slot| slot.index == 0),
                    "active tab visible"
                );
            }
        }
    }

    #[test]
    fn toolbar_collapses_with_width() {
        let toolbar = |width| {
            ChromeGeometry::new(Size::new(width, 24), &model(1))
                .toolbar
                .expect("toolbar")
        };
        assert!(matches!(toolbar(160).mode, Some(ModeControl::Segmented(_))));
        assert!(matches!(toolbar(100).mode, Some(ModeControl::Label(_))));
        assert!(matches!(toolbar(60).mode, Some(ModeControl::Glyph(_))));
        assert!(toolbar(160).engine.is_some());
        assert!(toolbar(80).engine.is_none());
    }

    #[test]
    fn every_control_is_hit_where_it_is_placed() {
        for (width, height) in SIZES {
            let geometry = ChromeGeometry::new(
                Size::new(width, height),
                &ChromeModel {
                    find_open: true,
                    ..model(3)
                },
            );
            let at = |rect: Rect| geometry.target_at(Point::new(rect.x, rect.y));
            let toolbar = geometry.toolbar.expect("toolbar");
            assert_eq!(at(toolbar.back), Some(ChromeTarget::Back));
            assert_eq!(at(toolbar.forward), Some(ChromeTarget::Forward));
            assert_eq!(at(toolbar.reload), Some(ChromeTarget::Reload));
            assert_eq!(at(toolbar.omnibox), Some(ChromeTarget::Omnibox));
            assert_eq!(at(toolbar.menu), Some(ChromeTarget::Menu));
            match toolbar.mode.expect("mode control") {
                ModeControl::Segmented(segments) => {
                    for (mode, rect) in segments {
                        assert_eq!(at(rect), Some(ChromeTarget::Mode(mode)));
                    }
                }
                ModeControl::Label(rect) | ModeControl::Glyph(rect) => {
                    assert_eq!(at(rect), Some(ChromeTarget::ModeCycle));
                }
            }
            let strip = geometry.strip.clone().expect("strip");
            for slot in &strip.slots {
                assert_eq!(at(slot.rect), Some(ChromeTarget::Tab(slot.index)));
                assert_eq!(at(slot.close), Some(ChromeTarget::TabClose(slot.index)));
            }
            assert_eq!(at(strip.new_tab.unwrap()), Some(ChromeTarget::NewTab));
            let find = geometry.find.expect("find bar");
            assert_eq!(at(find.input), Some(ChromeTarget::FindInput));
            assert_eq!(at(find.previous), Some(ChromeTarget::FindPrevious));
            assert_eq!(at(find.next), Some(ChromeTarget::FindNext));
            assert_eq!(at(find.close), Some(ChromeTarget::FindClose));
            // The body outside floating panels is the document's.
            let body = geometry.layout.body;
            assert_eq!(geometry.target_at(Point::new(body.x, body.y + 4)), None);
        }
    }

    #[test]
    fn many_tabs_scroll_around_the_active_one() {
        let geometry = ChromeGeometry::new(
            Size::new(80, 24),
            &ChromeModel {
                active_tab: Some(20),
                ..model(30)
            },
        );
        let strip = geometry.strip.clone().expect("strip");
        let left = strip.more_left.expect("left indicator");
        assert!(strip.more_right.is_some());
        assert!(strip.slots.iter().any(|slot| slot.index == 20));
        assert_eq!(
            geometry.target_at(Point::new(left.x, 0)),
            Some(ChromeTarget::MoreLeft)
        );
    }

    #[test]
    fn popups_sit_under_their_buttons() {
        let geometry = ChromeGeometry::new(
            Size::new(100, 30),
            &ChromeModel {
                suggestions: 3,
                menu_items: Some(9),
                ..model(1)
            },
        );
        let toolbar = geometry.toolbar.expect("toolbar");
        let suggestions = geometry.suggestions.expect("suggestions");
        assert_eq!(suggestions.panel.x, toolbar.omnibox.x);
        assert_eq!(suggestions.rows.height, 3);
        let menu = geometry.menu.expect("menu");
        assert_eq!(menu.panel.right(), toolbar.menu.right());
        assert_eq!(
            geometry.target_at(Point::new(menu.rows.x, menu.rows.y + 2)),
            Some(ChromeTarget::MenuItem(2))
        );
    }
}
