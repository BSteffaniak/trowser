//! Small BMUX components for document structure BMUX does not provide:
//! container gutters, rules, document tables and image boxes.
//!
//! Text inside them is always laid out by BMUX's `TextBlock`; these only
//! place children and paint structural glyphs.

use std::sync::Arc;

use bmux_tui::component::{
    ChildLayout, Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::composition::TextBlock;
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Rect;
use bmux_tui::image::{
    ImageBounds, ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload,
    ImagePlacement,
};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;

/// Largest image height in rows.
pub const MAX_IMAGE_ROWS: u64 = 20;

fn to_i32(value: u64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_u16(value: u64) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// A fixed-width column beside content: a marker on the first row, or a
/// glyph repeated on every row (a quote bar). Its height follows the row it
/// is placed in (`VerticalAlignment::Stretch`).
pub struct Gutter {
    width: u64,
    first: String,
    rest: String,
    style: Style,
}

impl Gutter {
    /// A gutter showing `first` on its first row and `rest` on the others.
    #[must_use]
    pub fn new(
        width: u64,
        first: impl Into<String>,
        rest: impl Into<String>,
        style: Style,
    ) -> Self {
        Self {
            width,
            first: first.into(),
            rest: rest.into(),
            style,
        }
    }
}

impl Component for Gutter {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("gutter"),
            constraints.constrain(LogicalSize::new(self.width, 1)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = to_u16(layout.size.width);
        for row in 0..layout.size.height {
            let text = if row == 0 { &self.first } else { &self.rest };
            if !text.is_empty() {
                let line = Line::from_spans([Span::styled(text.as_str(), self.style)]);
                cx.write_line(LocalRect::new(0, to_i64(row), width, 1), &line);
            }
        }
    }
}

/// A horizontal rule across the available width.
pub struct Rule {
    glyph: &'static str,
    style: Style,
}

impl Rule {
    /// A rule drawn with `glyph`.
    #[must_use]
    pub const fn new(glyph: &'static str, style: Style) -> Self {
        Self { glyph, style }
    }
}

impl Component for Rule {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("rule"),
            constraints.constrain(LogicalSize::new(constraints.max_width(), 1)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.fill(
            LocalRect::new(0, 0, to_u16(layout.size.width), 1),
            self.glyph,
            self.style,
        );
    }
}

/// One cell of a [`DocTable`].
pub struct DocCell<'a> {
    /// Cell content.
    pub content: Box<dyn Component + 'a>,
    /// Plain text, for column width measurement.
    pub plain: String,
    /// Columns spanned.
    pub colspan: usize,
}

/// One row of a [`DocTable`].
pub struct DocRow<'a> {
    /// Cells in order.
    pub cells: Vec<DocCell<'a>>,
    /// Whether a rule follows this row (after the header).
    pub rule_after: bool,
}

/// A document table with columns separated by vertical rules.
///
/// Columns are sized like a browser's automatic table layout: natural widths
/// when they fit, otherwise minimum word widths plus a share of the rest.
/// Cell text wraps in BMUX `TextBlock`s.
pub struct DocTable<'a> {
    rows: Vec<DocRow<'a>>,
    border: Style,
}

/// Columns between cells: a space, a rule, a space.
const SEPARATOR: u64 = 3;
/// Narrowest useful column.
const MIN_COLUMN: u64 = 3;

impl<'a> DocTable<'a> {
    /// A table of `rows`.
    #[must_use]
    pub const fn new(rows: Vec<DocRow<'a>>, border: Style) -> Self {
        Self { rows, border }
    }

    fn columns(&self) -> usize {
        self.rows
            .iter()
            .map(|row| row.cells.iter().map(|cell| cell.colspan.max(1)).sum())
            .max()
            .unwrap_or(0)
    }

    /// Whether the table is too wide to show as columns at `width`.
    #[must_use]
    pub fn too_wide(&self, width: u64) -> bool {
        let columns = u64::try_from(self.columns()).unwrap_or(u64::MAX);
        columns > 1
            && width
                < columns
                    .saturating_mul(MIN_COLUMN + 3)
                    .saturating_add((columns - 1).saturating_mul(SEPARATOR))
    }

    fn column_widths(&self, available: u64) -> Vec<u64> {
        let columns = self.columns();
        let mut natural = vec![0_u64; columns];
        let mut minimum = vec![0_u64; columns];
        for row in &self.rows {
            let mut column = 0;
            for cell in &row.cells {
                if cell.colspan <= 1 && column < columns {
                    let width = |text: &str| u64::try_from(display_width(text)).unwrap_or(0);
                    let line = cell.plain.lines().map(width).max().unwrap_or(0);
                    let word = cell
                        .plain
                        .split_whitespace()
                        .map(width)
                        .max()
                        .unwrap_or(0)
                        .min(24);
                    natural[column] = natural[column].max(line);
                    minimum[column] = minimum[column].max(word).max(MIN_COLUMN.min(line));
                }
                column += cell.colspan.max(1);
            }
        }
        let gaps = u64::try_from(columns.saturating_sub(1)).unwrap_or(0) * SEPARATOR;
        let available = available.saturating_sub(gaps).max(1);
        let natural_total: u64 = natural.iter().sum();
        if natural_total <= available {
            return natural.into_iter().map(|width| width.max(1)).collect();
        }
        let minimum_total: u64 = minimum.iter().sum();
        if minimum_total >= available {
            // Scale the minimums down; words break inside cells.
            return minimum
                .iter()
                .map(|width| (width * available / minimum_total.max(1)).max(1))
                .collect();
        }
        let spare = available - minimum_total;
        let growth: u64 = natural
            .iter()
            .zip(&minimum)
            .map(|(natural, minimum)| natural.saturating_sub(*minimum))
            .sum();
        natural
            .iter()
            .zip(&minimum)
            .map(|(natural, minimum)| {
                minimum + natural.saturating_sub(*minimum) * spare / growth.max(1)
            })
            .collect()
    }
}

impl Component for DocTable<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let widths = self.column_widths(constraints.max_width());
        let mut children = Vec::new();
        let mut y = 0;
        for row in &self.rows {
            let mut x = 0;
            let mut column = 0;
            let mut height = 1;
            let mut row_children = Vec::new();
            for cell in &row.cells {
                let span = cell.colspan.max(1);
                let end = (column + span).min(widths.len());
                let width = widths[column.min(widths.len())..end].iter().sum::<u64>()
                    + u64::try_from(span.saturating_sub(1)).unwrap_or(0) * SEPARATOR;
                let node = cell
                    .content
                    .layout(Constraints::new(width, width, 0, None), cx);
                height = height.max(node.size.height);
                row_children.push(ChildLayout::new(x, y, node));
                x += width + SEPARATOR;
                column += span;
            }
            children.extend(row_children);
            y += height + u64::from(row.rule_after);
        }
        let width = widths.iter().sum::<u64>()
            + u64::try_from(widths.len().saturating_sub(1)).unwrap_or(0) * SEPARATOR;
        LayoutNode::with_children(
            LayoutId::new("table"),
            constraints.constrain(LogicalSize::new(width, y)),
            children,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let mut placed = layout.children.iter();
        for row in &self.rows {
            let cells: Vec<_> = placed.by_ref().take(row.cells.len()).collect();
            let Some(first) = cells.first() else {
                continue;
            };
            let top = first.y;
            let height = cells
                .iter()
                .map(|child| child.node.size.height)
                .max()
                .unwrap_or(1);
            for (cell, child) in row.cells.iter().zip(&cells) {
                cx.with_child_size(to_i32(child.x), to_i64(child.y), child.node.size, |cx| {
                    cell.content.paint(&child.node, cx);
                });
            }
            for child in cells.iter().skip(1) {
                let x = to_i32(child.x.saturating_sub(2));
                for row_offset in 0..height {
                    cx.set_cell(x, to_i64(top + row_offset), "│", self.border);
                }
            }
            if row.rule_after {
                let y = to_i64(top + height);
                let width = layout
                    .children
                    .iter()
                    .map(|child| child.x + child.node.size.width)
                    .max()
                    .unwrap_or(0);
                cx.fill(LocalRect::new(0, y, to_u16(width), 1), "─", self.border);
                for child in cells.iter().skip(1) {
                    cx.set_cell(to_i32(child.x.saturating_sub(2)), y, "┼", self.border);
                }
            }
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let cells = self.rows.iter().flat_map(|row| &row.cells);
        for (cell, child) in cells.zip(&layout.children) {
            let outcome = cx.with_child(child, |cx| cell.content.event(event, &child.node, cx));
            if outcome.is_handled() {
                return outcome;
            }
        }
        EventOutcome::Ignored
    }
}

/// An image shown with terminal graphics, sized from its aspect ratio.
pub struct ImageBox {
    key: ImageKey,
    payload: ImagePayload,
    pixel_width: u32,
    pixel_height: u32,
}

impl ImageBox {
    /// A PNG image.
    #[must_use]
    pub fn png(key: impl Into<String>, bytes: Arc<[u8]>, width: u32, height: u32) -> Self {
        Self {
            key: ImageKey::new(key.into()),
            payload: ImagePayload::Png {
                bytes,
                width,
                height,
            },
            pixel_width: width.max(1),
            pixel_height: height.max(1),
        }
    }

    /// Cells the image occupies within `max_width` columns. Terminal cells
    /// are assumed about twice as tall as wide for row allocation; BMUX fits
    /// the image exactly with the real cell size (`ImageFit::Contain`).
    #[must_use]
    pub fn cells(&self, max_width: u64) -> (u64, u64) {
        // About eight pixels per column at the page's own scale.
        let natural = u64::from(self.pixel_width).div_ceil(8).max(4);
        let width = natural.min(max_width).max(1);
        let height = (width * u64::from(self.pixel_height))
            .div_ceil(u64::from(self.pixel_width) * 2)
            .clamp(1, MAX_IMAGE_ROWS);
        (width, height)
    }
}

impl Component for ImageBox {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        let (width, height) = self.cells(constraints.max_width());
        LayoutNode::leaf(
            LayoutId::new("image"),
            constraints.constrain(LogicalSize::new(width, height)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = to_u16(layout.size.width);
        let height = to_u16(layout.size.height);
        let destination = Rect::new(0, 0, width, height);
        cx.push_image(ImageContribution::Present(ImagePlacement {
            key: self.key.clone(),
            payload: self.payload.clone(),
            destination,
            fit: ImageFit::Contain,
            allocation: Some(ImageBounds {
                x: 0,
                y: 0,
                width,
                height,
            }),
            clip: destination,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        }));
    }
}

/// Plain text of a cell for measurement, from its `TextBlock` source.
#[must_use]
pub fn plain_text(block: &TextBlock) -> String {
    block
        .text()
        .lines
        .iter()
        .map(Line::plain_text)
        .collect::<Vec<_>>()
        .join("\n")
}
