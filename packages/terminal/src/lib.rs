#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Terminal rendering for trowser.
//!
//! A [`SemanticPage`] becomes a [`document::Document`]: keyed items shown by a
//! BMUX `VirtualListComponent`, each built from BMUX composition primitives
//! (`TextBlock`, `Row`, `Column`) by [`items`]. The same components render the
//! plain-text output of non-interactive commands.

pub mod application;
pub mod components;
pub mod document;
pub mod icons;
pub mod items;
pub mod keymap;
pub mod layout;
pub mod omnibox;
pub mod runtime;
pub mod theme;
pub mod visual;

use std::collections::BTreeSet;
use std::fmt::Write as _;

use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Constraints, LayoutCx};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use trowser_render::SemanticPage;

use crate::document::Document;
use crate::items::{ItemContext, build_item};
use crate::theme::DocumentTheme;

/// Terminal rendering options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRenderOptions {
    /// Terminal width in cells.
    pub width: u16,
}

impl Default for TerminalRenderOptions {
    fn default() -> Self {
        Self { width: 80 }
    }
}

/// Which parts of a page are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderMode {
    /// The main content: the article without navigation, header, footer
    /// and sidebars.
    Reader,
    /// The whole page, with each run of navigation, header, footer and
    /// sidebar collapsed into one expandable line.
    Page,
    /// The page as the native engine lays it out on the terminal grid
    /// (native tabs only), painted from its cell layout. The default; tabs
    /// that can't be shown visually fall back to reader mode.
    #[default]
    Visual,
}

impl RenderMode {
    /// Returns the next render mode in the interactive cycle.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Visual => Self::Reader,
            Self::Reader => Self::Page,
            Self::Page => Self::Visual,
        }
    }

    /// Returns a compact user-facing label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reader => "reader",
            Self::Page => "page",
            Self::Visual => "visual",
        }
    }
}

/// Render a page as plain text, `options.width` columns wide, for
/// non-interactive output.
///
/// Links carry their number (`[3]`) and are listed with their URLs at the
/// end, so `trowser follow 3` can be used on the output.
#[must_use]
pub fn render_plain_text(
    page: &SemanticPage,
    options: &TerminalRenderOptions,
    mode: RenderMode,
) -> String {
    let document = Document::new(page, mode, &BTreeSet::new());
    let theme = DocumentTheme::terminal();
    let cx = ItemContext {
        theme: &theme,
        focus: None,
        search: None,
        graphics: false,
        revision: 0,
        number_links: true,
    };
    let width = options.width.max(10);
    let mut out = String::new();
    let mut layout_cx = LayoutCx::new();
    for item in document.items() {
        let component = build_item(page, &document, item, cx);
        let layout = component.layout(Constraints::for_width(u64::from(width)), &mut layout_cx);
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        if height == 0 {
            continue;
        }
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        {
            let mut frame = Frame::new(&mut buffer);
            let mut paint = PaintCx::new(&mut frame);
            component.paint(&layout, &mut paint);
        }
        for y in 0..height {
            let line = (0..width)
                .filter_map(|x| buffer.get(Point::new(x, y)))
                .map(|cell| cell.symbol.as_str())
                .collect::<String>();
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    let links = document.links();
    if !links.is_empty() {
        out.push_str("\nLinks:\n");
        for link in links {
            let _ = writeln!(out, "[{}] {}", link.id, link.url);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use trowser_render::{
        Block, BlockId, BlockKind, Container, SemanticPage, SemanticRegion, Table, TableCell,
        TableRow, TextRun, TextStyle,
    };

    use super::{RenderMode, TerminalRenderOptions, render_plain_text};

    fn render(blocks: Vec<Block>, width: u16) -> String {
        let page = SemanticPage {
            blocks,
            ..SemanticPage::default()
        };
        render_plain_text(&page, &TerminalRenderOptions { width }, RenderMode::Page)
    }

    #[test]
    fn wraps_paragraphs_and_numbers_links() {
        let text = render(
            vec![Block::new(
                BlockId(1),
                BlockKind::Paragraph {
                    runs: vec![
                        TextRun::plain("A terminal emulator, or "),
                        TextRun::link("terminal application", "https://e/app"),
                        TextRun::plain(", is a program."),
                    ],
                },
            )],
            30,
        );
        assert_eq!(
            text,
            "A terminal emulator, or\nterminal application [1], is a\nprogram.\n\nLinks:\n[1] https://e/app\n"
        );
    }

    #[test]
    fn headings_get_rules_and_lists_get_markers() {
        let item = |id: u32, item: u32, marker: &str, text: &str| {
            Block::new(BlockId(id), BlockKind::paragraph(text)).in_containers(vec![
                Container::ListItem {
                    item: BlockId(item),
                    marker: marker.to_string(),
                },
            ])
        };
        let text = render(
            vec![
                Block::new(BlockId(1), BlockKind::heading(2, "Background")),
                item(2, 10, "•", "first"),
                item(3, 11, "•", "second, which wraps onto the next row"),
                item(4, 12, "10.", "tenth"),
            ],
            24,
        );
        assert_eq!(
            text,
            "Background\n────────────────────────\n\n• first\n• second, which wraps\n  onto the next row\n10. tenth\n"
        );
    }

    #[test]
    fn quotes_draw_a_bar_on_every_row() {
        let text = render(
            vec![
                Block::new(BlockId(1), BlockKind::paragraph("one two three four five"))
                    .in_containers(vec![Container::Quote]),
            ],
            14,
        );
        assert_eq!(text, "│ one two\n│ three four\n│ five\n");
    }

    #[test]
    fn tables_size_columns_to_content() {
        let cell = |text: &str, header: bool| TableCell {
            runs: vec![TextRun::styled(text, TextStyle::NORMAL)],
            header,
            colspan: 1,
            numeric: false,
        };
        let text = render(
            vec![Block::new(
                BlockId(1),
                BlockKind::Table(Table {
                    caption: Vec::new(),
                    rows: vec![
                        TableRow {
                            header: true,
                            cells: vec![cell("Name", true), cell("Year", true)],
                        },
                        TableRow {
                            header: false,
                            cells: vec![cell("VT100", false), cell("1978", false)],
                        },
                    ],
                }),
            )],
            40,
        );
        assert_eq!(text, "Name  │ Year\n──────┼─────\nVT100 │ 1978\n");
    }

    #[test]
    fn reader_mode_drops_chrome_and_page_mode_collapses_it() {
        let page = SemanticPage {
            blocks: vec![
                Block::new(
                    BlockId(1),
                    BlockKind::Paragraph {
                        runs: vec![TextRun::link("Home", "/")],
                    },
                )
                .in_region(SemanticRegion::Navigation),
                Block::new(BlockId(2), BlockKind::paragraph("Article"))
                    .in_region(SemanticRegion::Main),
            ],
            ..SemanticPage::default()
        };
        let options = TerminalRenderOptions { width: 40 };
        let reader = render_plain_text(&page, &options, RenderMode::Reader);
        assert!(reader.starts_with("Article\n"), "{reader}");
        let full = render_plain_text(&page, &options, RenderMode::Page);
        assert!(
            full.starts_with("▸ Navigation · 1 link\n\nArticle\n"),
            "{full}"
        );
    }
}
