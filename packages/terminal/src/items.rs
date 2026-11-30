//! BMUX components for document items.
//!
//! [`DocumentSource`] is the `VirtualItemSource` of the document view: it
//! builds one component per [`Item`], and only for items the list measures or
//! shows. Text is laid out by BMUX `TextBlock`s; links inside text are
//! `TextSpanHit`s, so a link that wraps stays one target.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use bmux_tui::component::Element;
use bmux_tui::component::LogicalInsets;
use bmux_tui::composition::{
    Column, HitArea, Padding, Row, TextBlock, TextSpanHit, VerticalAlignment,
};
use bmux_tui::hit::HitRole;
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui::text_width::display_width;
use bmux_tui_components::virtual_list::{PinnedPlacement, VirtualItemSource};
use trowser_render::{
    Block, BlockId, BlockKind, Container, Control, ControlKind, Image, Media, SemanticPage,
    SemanticRegion, Table, TextRun, runs_text,
};

use crate::components::{DocCell, DocRow, DocTable, Gutter, ImageBox, Rule};
use crate::document::{Document, Item, ItemKey, ItemKind};
use crate::theme::DocumentTheme;

/// Hit id of a link.
#[must_use]
pub fn link_hit_id(link_id: u32) -> String {
    format!("browser.link.{link_id}")
}

/// Hit id of a form control.
#[must_use]
pub fn control_hit_id(control_id: u32) -> String {
    format!("browser.control.{control_id}")
}

/// Hit id of a `<details>` summary.
#[must_use]
pub fn disclosure_hit_id(block: BlockId) -> String {
    format!("browser.disclosure.{}", block.0)
}

/// Hit id of a media element.
#[must_use]
pub fn media_hit_id(block: BlockId) -> String {
    format!("browser.media.{}", block.0)
}

/// Hit id of a collapsed chrome region.
#[must_use]
pub fn region_hit_id(first: BlockId) -> String {
    format!("browser.region.{}", first.0)
}

/// What is focused for keyboard activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Focus {
    /// A link, by number.
    Link(u32),
    /// A control, by number.
    Control(u32),
    /// A `<details>` summary.
    Disclosure(BlockId),
    /// A media element.
    Media(BlockId),
    /// A collapsed chrome region.
    Region(BlockId),
}

impl Focus {
    /// The hit id painted for this target.
    #[must_use]
    pub fn hit_id(self) -> String {
        match self {
            Self::Link(id) => link_hit_id(id),
            Self::Control(id) => control_hit_id(id),
            Self::Disclosure(block) => disclosure_hit_id(block),
            Self::Media(block) => media_hit_id(block),
            Self::Region(block) => region_hit_id(block),
        }
    }

    /// Parse a hit id painted by this module.
    #[must_use]
    pub fn from_hit_id(id: &str) -> Option<Self> {
        let (kind, value) = id.strip_prefix("browser.")?.split_once('.')?;
        let value = value.parse::<u32>().ok()?;
        Some(match kind {
            "link" => Self::Link(value),
            "control" => Self::Control(value),
            "disclosure" => Self::Disclosure(BlockId(value)),
            "media" => Self::Media(BlockId(value)),
            "region" => Self::Region(BlockId(value)),
            _ => return None,
        })
    }
}

/// Paint-time state shared by every item.
#[derive(Debug, Clone, Copy)]
pub struct ItemContext<'a> {
    /// Styles.
    pub theme: &'a DocumentTheme,
    /// Focused target.
    pub focus: Option<Focus>,
    /// Lowercased search query to highlight.
    pub search: Option<&'a str>,
    /// Whether terminal graphics are available for image previews.
    pub graphics: bool,
    /// Revision of the page and mode; changes whenever items may lay out differently.
    pub revision: u64,
    /// Show each link's number after it (plain-text output, where there
    /// are no hints).
    pub number_links: bool,
}

/// The document as a virtual-list item source.
pub struct DocumentSource<'a> {
    /// The page.
    pub page: &'a SemanticPage,
    /// Its items.
    pub document: &'a Document,
    /// Shared paint state.
    pub cx: ItemContext<'a>,
}

impl DocumentSource<'_> {
    fn item(&self, index: usize) -> &Item {
        &self.document.items()[index]
    }
}

impl VirtualItemSource<ItemKey> for DocumentSource<'_> {
    fn len(&self) -> usize {
        self.document.items().len()
    }

    fn key(&self, index: usize) -> ItemKey {
        self.item(index).key
    }

    fn layout_revision(&self, _index: usize) -> u64 {
        self.cx.revision
    }

    fn paint_revision(&self, index: usize) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.cx.search.hash(&mut hasher);
        if let Some(focus) = self.cx.focus
            && self.item_holds(index, focus)
        {
            focus.hash(&mut hasher);
        }
        hasher.finish()
    }

    fn build(&self, index: usize) -> Element<'_> {
        build_item(self.page, self.document, self.item(index), self.cx)
    }

    fn build_pinned(&self, index: usize, placement: PinnedPlacement) -> Element<'_> {
        let _ = placement;
        build_item(self.page, self.document, self.item(index), self.cx)
    }

    fn section_header_level(&self, index: usize) -> Option<u16> {
        self.item(index).section_level
    }

    fn section_parent(&self, index: usize) -> Option<usize> {
        self.item(index).section_parent
    }
}

impl DocumentSource<'_> {
    /// Whether the item at `index` shows `focus`.
    fn item_holds(&self, index: usize, focus: Focus) -> bool {
        let item = self.item(index);
        match (&item.kind, focus) {
            (ItemKind::Block(block), Focus::Link(id)) => self
                .document
                .link(id)
                .is_some_and(|link| link.block == self.page.blocks[*block].id),
            (ItemKind::Block(block), Focus::Control(id)) => self
                .document
                .control_by_id(id)
                .is_some_and(|control| control.block == self.page.blocks[*block].id),
            (ItemKind::Block(block), Focus::Disclosure(id) | Focus::Media(id)) => {
                self.page.blocks[*block].id == id
            }
            (ItemKind::Region { .. }, Focus::Region(id)) => item.key == ItemKey::Region(id),
            _ => false,
        }
    }
}

/// Build the component of one item: its block (or region summary) behind
/// its container gutters, with its top margin.
#[must_use]
pub fn build_item<'a>(
    page: &'a SemanticPage,
    document: &'a Document,
    item: &Item,
    cx: ItemContext<'a>,
) -> Element<'a> {
    let content = match &item.kind {
        ItemKind::Block(index) => {
            let block = &page.blocks[*index];
            let content = block_content(block, document, cx);
            with_gutters(block, &item.opens, content, cx.theme)
        }
        ItemKind::Region {
            region,
            blocks,
            links,
        } => region_summary(item.key, *region, blocks.len(), *links, cx),
    };
    if item.margin_top == 0 {
        content
    } else {
        Element::new(Padding::from_element(
            LogicalInsets::new(u64::from(item.margin_top), 0, 0, 0),
            content,
        ))
    }
}

fn with_gutters<'a>(
    block: &Block,
    opens: &[bool],
    content: Element<'a>,
    theme: &DocumentTheme,
) -> Element<'a> {
    if block.containers.is_empty() {
        return content;
    }
    let mut row = Row::new().alignment(VerticalAlignment::Stretch);
    let mut quoted = false;
    for (container, opens) in block.containers.iter().zip(opens.iter().copied()) {
        row = match container {
            Container::ListItem { marker, .. } => {
                let width = marker_width(marker);
                if width == 0 {
                    continue;
                }
                let shown = if opens {
                    format!(
                        "{marker:>width$} ",
                        width = usize::try_from(width - 1).unwrap_or(1)
                    )
                } else {
                    String::new()
                };
                row.child(Gutter::new(width, shown, "", theme.marker))
            }
            Container::Quote => {
                quoted = true;
                row.child(Gutter::new(2, "│ ", "│ ", theme.quote_bar))
            }
            Container::Indent => row.child(Gutter::new(3, "", "", Style::new())),
        };
    }
    let content = if quoted {
        Element::new(bmux_tui::composition::StyleScope::from_element(
            content,
            theme.quote_text,
        ))
    } else {
        content
    };
    Element::new(row.flex(bmux_tui::composition::Flex::from_element(1, content)))
}

/// Gutter columns a list marker takes: ordered markers align on a
/// three-column field, bullets take two.
fn marker_width(marker: &str) -> u64 {
    let width = u64::try_from(display_width(marker)).unwrap_or(0);
    if width == 0 {
        0
    } else if marker.ends_with('.') {
        width.max(3) + 1
    } else {
        width + 1
    }
}

fn block_content<'a>(block: &'a Block, document: &Document, cx: ItemContext<'a>) -> Element<'a> {
    let theme = cx.theme;
    match &block.kind {
        BlockKind::Heading { level, runs } => {
            let text = rich_text(block.id, runs, document, cx, theme.heading(*level));
            if *level <= 2 {
                let glyph = if *level == 1 { "━" } else { "─" };
                Element::new(
                    Column::new()
                        .child(text)
                        .child(Rule::new(glyph, theme.heading_rule)),
                )
            } else {
                Element::new(text)
            }
        }
        BlockKind::Paragraph { runs } => {
            Element::new(rich_text(block.id, runs, document, cx, theme.text))
        }
        BlockKind::Code { text, language } => code_block(text, language.as_deref(), theme),
        BlockKind::Table(table) => table_block(block.id, table, document, cx),
        BlockKind::Rule => Element::new(Rule::new("─", theme.border)),
        BlockKind::Image(image) => image_block(block.id, image, document, cx),
        BlockKind::Media(media) => media_block(block.id, media, cx),
        BlockKind::Control(control) => control_block(block.id, control, document, cx),
        BlockKind::Disclosure { runs, open, .. } => {
            let focus = cx.focus == Some(Focus::Disclosure(block.id));
            let mut spans = vec![Span::styled(if *open { "▾ " } else { "▸ " }, theme.marker)];
            spans.extend(runs.iter().map(|run| {
                let style = theme.inline(run.style, false).add_modifier(Modifier::BOLD);
                Span::styled(run.text.clone(), if focus { theme.focused } else { style })
            }));
            Element::new(
                HitArea::new(
                    disclosure_hit_id(block.id),
                    TextBlock::new(Text::from_lines(vec![Line::from_spans(spans)]))
                        .wrap(TextWrap::Word),
                )
                .role(HitRole::Action),
            )
        }
    }
}

/// Wrapped rich text with one hit region per link run.
fn rich_text(
    block: BlockId,
    runs: &[TextRun],
    document: &Document,
    cx: ItemContext<'_>,
    base: Style,
) -> TextBlock {
    rich_text_from(block, runs, 0, document, cx, base)
}

/// [`rich_text`] for runs numbered from `first_run` (table cells index runs
/// across the whole table).
fn rich_text_from(
    block: BlockId,
    runs: &[TextRun],
    first_run: usize,
    document: &Document,
    cx: ItemContext<'_>,
    base: Style,
) -> TextBlock {
    let theme = cx.theme;
    let mut lines = vec![Line::new()];
    let mut hits = Vec::new();
    let mut offset = 0;
    for (index, run) in runs.iter().enumerate() {
        let link_id = run
            .link
            .as_ref()
            .and_then(|_| document.link_id(block, Some(first_run + index)));
        let mut style = base.patch(theme.inline(run.style, link_id.is_some()));
        if link_id.is_some_and(|id| cx.focus == Some(Focus::Link(id))) {
            style = style.patch(theme.focused);
        }
        let start = offset;
        for (part_index, part) in run.text.split('\n').enumerate() {
            if part_index > 0 {
                lines.push(Line::new());
                offset += 1;
            }
            if part.is_empty() {
                continue;
            }
            let line = lines.last_mut().expect("one line always exists");
            push_highlighted(line, part, style, cx);
            offset += part.len();
        }
        if let Some(id) = link_id
            && offset > start
        {
            hits.push(
                TextSpanHit::new(start..offset, link_hit_id(id))
                    .focusable(true)
                    .tab_order(i32::try_from(id).unwrap_or(i32::MAX)),
            );
            if cx.number_links {
                let number = format!(" [{id}]");
                offset += number.len();
                lines
                    .last_mut()
                    .expect("one line always exists")
                    .push_span(Span::styled(number, theme.muted));
            }
        }
    }
    TextBlock::new(Text::from_lines(lines))
        .wrap(TextWrap::Word)
        // Wrapped rows drop the space they break at, so a wrapping link's
        // hit region ends on its last character.
        .trim(true)
        .style(base)
        .span_hits(hits)
}

/// Push `text` onto `line`, highlighting search matches.
fn push_highlighted(line: &mut Line, text: &str, style: Style, cx: ItemContext<'_>) {
    let Some(query) = cx.search.filter(|query| !query.is_empty()) else {
        line.push_span(Span::styled(text.to_string(), style));
        return;
    };
    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths outside ASCII; only highlight when
    // offsets still line up.
    if lower.len() != text.len() {
        line.push_span(Span::styled(text.to_string(), style));
        return;
    }
    let mut rest = 0;
    for (start, _) in lower.match_indices(query) {
        if start < rest {
            continue;
        }
        if start > rest {
            line.push_span(Span::styled(text[rest..start].to_string(), style));
        }
        let end = start + query.len();
        line.push_span(Span::styled(
            text[start..end].to_string(),
            style.patch(cx.theme.search_match),
        ));
        rest = end;
    }
    if rest < text.len() {
        line.push_span(Span::styled(text[rest..].to_string(), style));
    }
}

fn code_block<'a>(text: &str, language: Option<&str>, theme: &DocumentTheme) -> Element<'a> {
    let lines = text
        .lines()
        .map(|line| Line::from_spans([Span::styled(line.replace('\t', "    "), theme.code_block)]))
        .collect::<Vec<_>>();
    let body = TextBlock::new(Text::from_lines(lines))
        .wrap(TextWrap::Character)
        .trim(false);
    let bar = Gutter::new(2, "▎ ", "▎ ", theme.code_label);
    let body = Row::new()
        .alignment(VerticalAlignment::Stretch)
        .child(bar)
        .flex_child(1, body);
    match language.filter(|language| !language.is_empty()) {
        Some(language) => Element::new(
            Column::new()
                .child(
                    TextBlock::new(format!("  {language}"))
                        .style(theme.code_label)
                        .wrap(TextWrap::None),
                )
                .child(body),
        ),
        None => Element::new(body),
    }
}

fn table_block<'a>(
    block: BlockId,
    table: &'a Table,
    document: &Document,
    cx: ItemContext<'a>,
) -> Element<'a> {
    let theme = cx.theme;
    let mut run_index = 0;
    let header_rows = table.rows.iter().take_while(|row| row.header).count();
    // Right-align a column only when every body cell in it is numeric.
    let mut numeric_columns = Vec::<bool>::new();
    for row in table.rows.iter().skip(header_rows) {
        let mut column = 0;
        for cell in &row.cells {
            if cell.colspan <= 1 && !cell.runs.is_empty() {
                if numeric_columns.len() <= column {
                    numeric_columns.resize(column + 1, true);
                }
                numeric_columns[column] &= cell.numeric;
            }
            column += usize::from(cell.colspan.max(1));
        }
    }
    let rows = table
        .rows
        .iter()
        .enumerate()
        .map(|(row_index, row)| {
            let mut column = 0;
            let cells = row
                .cells
                .iter()
                .map(|cell| {
                    let numeric = numeric_columns.get(column).copied().unwrap_or(false);
                    column += usize::from(cell.colspan.max(1));
                    let base = if cell.header || row.header {
                        theme.table_header
                    } else {
                        theme.text
                    };
                    let mut text = rich_text_from(block, &cell.runs, run_index, document, cx, base);
                    if numeric {
                        text = text.alignment(bmux_tui::text_block::Alignment::Right);
                    }
                    run_index += cell.runs.len();
                    DocCell {
                        plain: runs_text(&cell.runs),
                        content: Box::new(text),
                        colspan: usize::from(cell.colspan.max(1)),
                    }
                })
                .collect();
            DocRow {
                cells,
                rule_after: header_rows > 0 && row_index + 1 == header_rows,
            }
        })
        .collect();
    let table_component = DocTable::new(rows, theme.border);
    let caption = (!table.caption.is_empty())
        .then(|| rich_text(block, &table.caption, document, cx, theme.muted));
    let mut column = Column::new();
    if let Some(caption) = caption {
        column = column.child(caption);
    }
    Element::new(column.child(table_component))
}

#[allow(
    clippy::option_if_let_else,
    reason = "the three presentations read clearer as one match"
)]
fn image_block<'a>(
    block: BlockId,
    image: &'a Image,
    document: &Document,
    cx: ItemContext<'a>,
) -> Element<'a> {
    let theme = cx.theme;
    let link_id = image
        .link
        .as_ref()
        .and_then(|_| document.link_id(block, None));
    let alt = if image.alt.is_empty() {
        "image".to_string()
    } else {
        image.alt.clone()
    };
    let mut label_style = if link_id.is_some() {
        theme.link
    } else {
        theme.muted
    };
    if link_id.is_some_and(|id| cx.focus == Some(Focus::Link(id))) {
        label_style = label_style.patch(theme.focused);
    }
    let label = TextBlock::new(Text::from_lines(vec![Line::from_spans([
        Span::styled("▣ ", theme.muted),
        Span::styled(alt, label_style),
    ])]))
    .wrap(TextWrap::Word);
    let preview = image
        .preview
        .as_ref()
        .filter(|preview| cx.graphics && !preview.is_empty() && preview.mime_type == "image/png");
    let content: Element<'a> = match preview {
        Some(preview) => {
            let (width, height) = preview
                .intrinsic_dimensions()
                .or_else(|| preview.width.zip(preview.height))
                .unwrap_or((1, 1));
            let key = format!("trowser.image.{}.{}", block.0, preview.data.len());
            let picture = ImageBox::png(key, Arc::from(preview.data.as_slice()), width, height);
            Element::new(Column::new().child(picture).child(label))
        }
        None => Element::new(label),
    };
    match link_id {
        Some(id) => {
            Element::new(HitArea::from_element(link_hit_id(id), content).role(HitRole::Action))
        }
        None => content,
    }
}

fn media_block<'a>(block: BlockId, media: &Media, cx: ItemContext<'a>) -> Element<'a> {
    let theme = cx.theme;
    let mut parts = vec![media.kind.label().to_string()];
    if !media.label.is_empty() {
        parts.push(media.label.clone());
    }
    if let Some(duration) = media.state.duration_seconds {
        parts.push(format!("{}:{:02}", duration / 60, duration % 60));
    }
    let playable = media.action_id.is_some();
    let icon = if playable && !media.state.paused {
        "⏸ "
    } else {
        "▶ "
    };
    let focus = cx.focus == Some(Focus::Media(block));
    let style = if focus { theme.focused } else { theme.control };
    let text = TextBlock::new(Text::from_lines(vec![Line::from_spans([
        Span::styled(icon, theme.marker),
        Span::styled(parts.join(" · "), style),
    ])]))
    .wrap(TextWrap::Word);
    if playable {
        Element::new(HitArea::new(media_hit_id(block), text).role(HitRole::Action))
    } else {
        Element::new(text)
    }
}

fn control_block<'a>(
    block: BlockId,
    control: &Control,
    document: &Document,
    cx: ItemContext<'a>,
) -> Element<'a> {
    let theme = cx.theme;
    let Some(number) = document.control(block).map(|control| control.id) else {
        return Element::new(TextBlock::new(control.label.clone()));
    };
    let focus = cx.focus == Some(Focus::Control(number));
    let mut style = if control.disabled {
        theme.muted
    } else {
        theme.control
    };
    if focus {
        style = style.patch(theme.focused);
    }
    let label = control.label.as_str();
    let field = |value: &str, placeholder: &str| {
        let shown = if value.is_empty() { placeholder } else { value };
        let width = display_width(shown).clamp(16, 48);
        let padding = width.saturating_sub(display_width(shown));
        format!("[{shown}{}]", "_".repeat(padding))
    };
    let spans = match control.kind {
        ControlKind::Button | ControlKind::Other => {
            vec![Span::styled(
                format!("[ {} ]", label_or(label, "button")),
                style,
            )]
        }
        ControlKind::Checkbox | ControlKind::Radio => {
            let checked = control.checked.unwrap_or(false);
            let mark = match (control.kind, checked) {
                (ControlKind::Radio, true) => "(•)",
                (ControlKind::Radio, false) => "( )",
                (_, true) => "[x]",
                (_, false) => "[ ]",
            };
            vec![
                Span::styled(format!("{mark} "), style),
                Span::styled(label.to_string(), theme.text),
            ]
        }
        ControlKind::TextInput | ControlKind::TextArea => labelled(
            label,
            field(&control.value, &control.placeholder),
            style,
            theme,
        ),
        ControlKind::Password => {
            let dots = if control.value.is_empty() {
                ""
            } else {
                "••••••"
            };
            labelled(label, field(dots, &control.placeholder), style, theme)
        }
        ControlKind::Select => labelled(
            label,
            format!("[{} ▾]", label_or(&control.value, "choose")),
            style,
            theme,
        ),
    };
    Element::new(
        HitArea::new(
            control_hit_id(number),
            TextBlock::new(Text::from_lines(vec![Line::from_spans(spans)])).wrap(TextWrap::Word),
        )
        .role(HitRole::Action),
    )
}

fn label_or<'a>(label: &'a str, fallback: &'a str) -> &'a str {
    if label.trim().is_empty() {
        fallback
    } else {
        label
    }
}

fn labelled(label: &str, field: String, style: Style, theme: &DocumentTheme) -> Vec<Span> {
    let mut spans = Vec::new();
    if !label.is_empty() {
        spans.push(Span::styled(format!("{label} "), theme.text));
    }
    spans.push(Span::styled(field, style));
    spans
}

fn region_summary(
    key: ItemKey,
    region: SemanticRegion,
    blocks: usize,
    links: usize,
    cx: ItemContext<'_>,
) -> Element<'static> {
    let theme = cx.theme;
    let ItemKey::Region(first) = key else {
        return Element::new(TextBlock::new(""));
    };
    let focus = cx.focus == Some(Focus::Region(first));
    let mut name = region.label().to_string();
    if let Some(first) = name.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    let detail = if links > 0 {
        format!("{links} link{}", if links == 1 { "" } else { "s" })
    } else {
        format!("{blocks} item{}", if blocks == 1 { "" } else { "s" })
    };
    let style = if focus { theme.focused } else { theme.region };
    Element::new(
        HitArea::new(
            region_hit_id(first),
            TextBlock::new(Text::from_lines(vec![Line::from_spans([
                Span::styled("▸ ", theme.marker),
                Span::styled(format!("{name} · {detail}"), style),
            ])]))
            .wrap(TextWrap::Word),
        )
        .role(HitRole::Action),
    )
}
