#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Semantic render model and sanitization helpers for trowser.
//!
//! A [`SemanticPage`] is a flat sequence of leaf [`Block`]s in document order.
//! Structure that encloses blocks (list items, quotes, indented definitions)
//! is carried on each block as its [`Container`] path, so renderers can treat
//! every block as one independently measured, keyed item while still drawing
//! list markers, quote bars and indentation.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use trowser_session_models::ActionId;

/// A sanitized page model suitable for terminal rendering.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SemanticPage {
    /// Page URL.
    pub url: String,
    /// Page title.
    pub title: String,
    /// Leaf blocks in document order.
    pub blocks: Vec<Block>,
    /// Viewport used by the browser when extracting this page.
    pub viewport: Option<SemanticViewport>,
    /// Browser vertical scroll offset in CSS pixels at extraction time.
    pub scroll_y_px: u32,
    /// The page could not be loaded: this one says why.
    pub failed: bool,
    /// What the user should know about how the page is shown.
    pub notice: Option<PageNotice>,
}

/// A remark about a page that is not part of it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PageNotice {
    /// What is the matter, in a few words.
    pub title: String,
    /// Why.
    pub detail: String,
    /// Whether loading the page again may help.
    pub retry: bool,
}

impl SemanticPage {
    /// A page holding one paragraph of plain text, for messages and errors.
    #[must_use]
    pub fn message(url: impl Into<String>, title: impl Into<String>, lines: &[&str]) -> Self {
        let blocks = lines
            .iter()
            .zip(1_u32..)
            .map(|(line, id)| Block::new(BlockId(id), BlockKind::paragraph(*line)))
            .collect();
        Self {
            url: url.into(),
            title: title.into(),
            blocks,
            ..Self::default()
        }
    }

    /// Every link on the page, numbered from 1 in document order.
    ///
    /// Numbering covers all regions and does not depend on how a renderer
    /// filters blocks, so `follow <id>` means the same link everywhere. A
    /// link element whose text spans several blocks or runs (a card) is one
    /// link: it keeps the number of its first occurrence.
    #[must_use]
    pub fn links(&self) -> Vec<PageLink> {
        self.link_occurrences().0
    }

    /// The numbered links, and the number of every link occurrence keyed by
    /// block and run (see [`PageLink::run_index`]).
    #[must_use]
    pub fn link_occurrences(&self) -> (Vec<PageLink>, Vec<LinkOccurrence>) {
        let mut links: Vec<PageLink> = Vec::new();
        let mut occurrences = Vec::new();
        let mut by_action = std::collections::BTreeMap::new();
        for block in &self.blocks {
            for (run_index, target) in block.link_targets() {
                let known = target
                    .action_id
                    .as_ref()
                    .and_then(|action| by_action.get(action.as_str()).copied());
                let id = if let Some(id) = known {
                    if let Some(link) = links.get_mut(usize::try_from(id).unwrap_or(0) - 1)
                        && !target.text.is_empty()
                    {
                        if !link.text.is_empty() {
                            link.text.push(' ');
                        }
                        link.text.push_str(&target.text);
                    }
                    id
                } else {
                    let id = u32::try_from(links.len() + 1).unwrap_or(u32::MAX);
                    if let Some(action) = &target.action_id {
                        by_action.insert(action.as_str().to_owned(), id);
                    }
                    links.push(PageLink {
                        id,
                        block: block.id,
                        run_index,
                        text: target.text,
                        url: target.url,
                        action_id: target.action_id,
                    });
                    id
                };
                occurrences.push(((block.id, run_index), id));
            }
        }
        (links, occurrences)
    }

    /// Every form control on the page, numbered from 1 in document order.
    #[must_use]
    pub fn controls(&self) -> Vec<PageControl> {
        self.blocks
            .iter()
            .filter_map(|block| match &block.kind {
                BlockKind::Control(control) => Some((block.id, control)),
                _ => None,
            })
            .zip(1_u32..)
            .map(|((block, control), id)| PageControl {
                id,
                block,
                label: control.label.clone(),
                action_id: control.action_id.clone(),
            })
            .collect()
    }

    /// Whether any block belongs to the main content region.
    #[must_use]
    pub fn has_main_region(&self) -> bool {
        self.blocks
            .iter()
            .any(|block| block.region == SemanticRegion::Main)
    }
}

/// Browser viewport used for responsive layout extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SemanticViewport {
    /// Viewport width in CSS pixels.
    pub width_px: u32,
    /// Viewport height in CSS pixels.
    pub height_px: u32,
}

impl SemanticViewport {
    /// Creates a viewport from terminal cells and approximate cell size.
    #[must_use]
    pub fn from_terminal_cells(width_cells: u16, height_cells: u16) -> Self {
        Self {
            width_px: u32::from(width_cells).saturating_mul(9).max(1),
            height_px: u32::from(height_cells).saturating_mul(18).max(1),
        }
    }
}

/// Browser-derived geometry of a block.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BlockLayout {
    /// Element x coordinate in CSS pixels.
    pub x: f64,
    /// Element y coordinate in CSS pixels, relative to the document top.
    pub y: f64,
    /// Element width in CSS pixels.
    pub width: f64,
    /// Element height in CSS pixels.
    pub height: f64,
}

impl BlockLayout {
    /// Returns true when this layout hint has a useful non-empty rectangle.
    #[must_use]
    pub fn is_non_empty(self) -> bool {
        self.width > 0.0 && self.height > 0.0
    }
}

/// Browser landmark region a block belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum SemanticRegion {
    /// Main page or article content.
    Main,
    /// Top-level page header.
    Header,
    /// Navigation links.
    Navigation,
    /// Sidebar/aside content.
    Aside,
    /// Footer content.
    Footer,
    /// Outside any landmark.
    #[default]
    Unknown,
}

impl SemanticRegion {
    /// A short label for this region.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Header => "header",
            Self::Navigation => "navigation",
            Self::Aside => "aside",
            Self::Footer => "footer",
            Self::Unknown => "page",
        }
    }

    /// Whether this region is page chrome rather than content.
    #[must_use]
    pub const fn is_chrome(self) -> bool {
        matches!(
            self,
            Self::Header | Self::Navigation | Self::Aside | Self::Footer
        )
    }
}

/// Identity of a block, stable across extractions of the same document.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct BlockId(pub u32);

/// One leaf block of a page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Block {
    /// Stable identity of this block.
    pub id: BlockId,
    /// What the block shows.
    pub kind: BlockKind,
    /// Landmark region the block belongs to.
    #[serde(default)]
    pub region: SemanticRegion,
    /// Enclosing structure, outermost first.
    #[serde(default)]
    pub containers: Vec<Container>,
    /// Browser geometry, when known.
    #[serde(default)]
    pub layout: Option<BlockLayout>,
}

impl Block {
    /// A block in no region and no container.
    #[must_use]
    pub const fn new(id: BlockId, kind: BlockKind) -> Self {
        Self {
            id,
            kind,
            region: SemanticRegion::Unknown,
            containers: Vec::new(),
            layout: None,
        }
    }

    /// Set the region of this block.
    #[must_use]
    pub const fn in_region(mut self, region: SemanticRegion) -> Self {
        self.region = region;
        self
    }

    /// Set the container path of this block.
    #[must_use]
    pub fn in_containers(mut self, containers: Vec<Container>) -> Self {
        self.containers = containers;
        self
    }

    /// The links of this block in order, with the index of the inline run
    /// that holds each (`None` for a link that is the whole block).
    fn link_targets(&self) -> Vec<(Option<usize>, LinkTarget)> {
        let from_runs = |runs: &[TextRun]| {
            runs.iter()
                .enumerate()
                .filter_map(|(index, run)| {
                    run.link.as_ref().map(|link| {
                        (
                            Some(index),
                            LinkTarget {
                                text: run.text.trim().to_string(),
                                url: link.url.clone(),
                                action_id: link.action_id.clone(),
                            },
                        )
                    })
                })
                .collect::<Vec<_>>()
        };
        match &self.kind {
            BlockKind::Heading { runs, .. } | BlockKind::Paragraph { runs } => from_runs(runs),
            // Table runs are indexed across all cells in row order.
            BlockKind::Table(table) => {
                let runs = table.cell_runs().cloned().collect::<Vec<_>>();
                from_runs(&runs)
            }
            BlockKind::Image(image) => image.link.as_ref().map_or_default(|link| {
                vec![(
                    None,
                    LinkTarget {
                        text: image.alt.clone(),
                        url: link.url.clone(),
                        action_id: link.action_id.clone(),
                    },
                )]
            }),
            BlockKind::Code { .. }
            | BlockKind::Rule
            | BlockKind::Media(_)
            | BlockKind::Control(_)
            | BlockKind::Disclosure { .. } => Vec::new(),
        }
    }

    /// Plain text of this block, for search and outlines.
    #[must_use]
    pub fn plain_text(&self) -> String {
        match &self.kind {
            BlockKind::Heading { runs, .. }
            | BlockKind::Paragraph { runs }
            | BlockKind::Disclosure { runs, .. } => runs_text(runs),
            BlockKind::Code { text, .. } => text.clone(),
            BlockKind::Table(table) => table
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| runs_text(&cell.runs))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            BlockKind::Rule => String::new(),
            BlockKind::Image(image) => image.alt.clone(),
            BlockKind::Media(media) => media.label.clone(),
            BlockKind::Control(control) => control.label.clone(),
        }
    }
}

/// Concatenated text of inline runs.
#[must_use]
pub fn runs_text(runs: &[TextRun]) -> String {
    runs.iter().map(|run| run.text.as_str()).collect()
}

/// Structure enclosing a block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Container {
    /// An item of a list. Every block of one item shares `item`; the first
    /// shows `marker` (a bullet or `3.`), the rest align under its text.
    ListItem {
        /// Identity of the list item.
        item: BlockId,
        /// Rendered marker text.
        marker: String,
    },
    /// A block quotation.
    Quote,
    /// Indented content such as a definition description.
    Indent,
}

/// What a block shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockKind {
    /// Heading with one-based HTML level.
    Heading {
        /// Heading level, 1 to 6.
        level: u8,
        /// Inline content.
        runs: Vec<TextRun>,
    },
    /// Flowing text: a paragraph, a list item's text, a caption.
    Paragraph {
        /// Inline content.
        runs: Vec<TextRun>,
    },
    /// Preformatted text.
    Code {
        /// Text with its line breaks.
        text: String,
        /// Declared language, when present.
        language: Option<String>,
    },
    /// Tabular data.
    Table(Table),
    /// Thematic break.
    Rule,
    /// Image.
    Image(Image),
    /// Video, audio, canvas, iframe, embed, or object.
    Media(Media),
    /// Form control.
    Control(Control),
    /// The summary of a `<details>` element; activating it toggles the
    /// details open or closed.
    Disclosure {
        /// Summary content.
        runs: Vec<TextRun>,
        /// Whether the details are open.
        open: bool,
        /// Action that toggles the details.
        action_id: Option<ActionId>,
    },
}

impl BlockKind {
    /// A paragraph of plain text.
    #[must_use]
    pub fn paragraph(text: impl Into<String>) -> Self {
        Self::Paragraph {
            runs: vec![TextRun::plain(text)],
        }
    }

    /// A heading of plain text.
    #[must_use]
    pub fn heading(level: u8, text: impl Into<String>) -> Self {
        Self::Heading {
            level,
            runs: vec![TextRun::plain(text)],
        }
    }
}

/// Inline text style flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub struct TextStyle(pub u8);

impl TextStyle {
    /// No styling.
    pub const NORMAL: Self = Self(0);
    /// Strong importance (bold).
    pub const STRONG: Self = Self(1);
    /// Emphasis (italic).
    pub const EMPHASIS: Self = Self(1 << 1);
    /// Inline code.
    pub const CODE: Self = Self(1 << 2);
    /// Struck-through text.
    pub const STRIKE: Self = Self(1 << 3);
    /// Highlighted text (`<mark>`).
    pub const MARK: Self = Self(1 << 4);
    /// Secondary text the page sets smaller than its body text.
    pub const MUTED: Self = Self(1 << 5);

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// These flags plus `other`'s.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Target of a link.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Link {
    /// Resolved URL.
    pub url: String,
    /// Action that activates the link in the browser.
    pub action_id: Option<ActionId>,
}

/// A run of inline text with one style and link.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TextRun {
    /// Run text. Whitespace is already collapsed as the browser renders it;
    /// `\n` is a hard line break.
    pub text: String,
    /// Inline style.
    pub style: TextStyle,
    /// Link this run belongs to.
    pub link: Option<Link>,
}

impl TextRun {
    /// An unstyled run.
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// A styled run.
    #[must_use]
    pub fn styled(text: impl Into<String>, style: TextStyle) -> Self {
        Self {
            text: text.into(),
            style,
            link: None,
        }
    }

    /// A link run.
    #[must_use]
    pub fn link(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: TextStyle::NORMAL,
            link: Some(Link {
                url: url.into(),
                action_id: None,
            }),
        }
    }
}

/// Table data.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Table {
    /// Caption content.
    pub caption: Vec<TextRun>,
    /// Rows in order; header rows first when the table declares them.
    pub rows: Vec<TableRow>,
}

impl Table {
    /// Every cell run in row order: the index space of
    /// [`PageLink::run_index`] for links in this table.
    pub fn cell_runs(&self) -> impl Iterator<Item = &TextRun> {
        self.rows
            .iter()
            .flat_map(|row| &row.cells)
            .flat_map(|cell| &cell.runs)
    }
}

/// A table row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TableRow {
    /// Whether this row belongs to the table head.
    pub header: bool,
    /// Cells in order.
    pub cells: Vec<TableCell>,
}

/// A table cell.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TableCell {
    /// Cell content.
    pub runs: Vec<TextRun>,
    /// Whether this is a header cell.
    pub header: bool,
    /// Columns spanned, at least 1.
    pub colspan: u16,
    /// Whether the content is numeric-looking and right aligned.
    pub numeric: bool,
}

/// An image.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Image {
    /// Alternative text.
    pub alt: String,
    /// Source URL.
    pub url: String,
    /// Intrinsic width in pixels.
    pub width: Option<u32>,
    /// Intrinsic height in pixels.
    pub height: Option<u32>,
    /// Captured pixels for terminal graphics.
    pub preview: Option<ImagePreview>,
    /// Link the image belongs to.
    pub link: Option<Link>,
}

/// Browser-derived media/embed kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MediaKind {
    /// Unknown embedded or replaced content.
    #[default]
    Unknown,
    /// HTML video element.
    Video,
    /// HTML audio element.
    Audio,
    /// Canvas drawing surface.
    Canvas,
    /// Nested browsing context.
    Iframe,
    /// Generic embed element.
    Embed,
    /// Generic object element.
    Object,
}

impl MediaKind {
    /// Returns a compact lowercase label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "media",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Canvas => "canvas",
            Self::Iframe => "iframe",
            Self::Embed => "embed",
            Self::Object => "object",
        }
    }
}

/// Browser-derived media source candidate.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaSource {
    /// Source URL.
    pub url: String,
    /// Declared MIME type, when present.
    pub mime_type: String,
    /// Declared media query, when present.
    pub media: String,
}

/// Playback state of a media element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaState {
    /// Duration in whole seconds, when known.
    pub duration_seconds: Option<u32>,
    /// Current position in whole seconds, when known.
    pub current_time_seconds: Option<u32>,
    /// Whether playback is paused.
    pub paused: bool,
    /// Whether audio is muted.
    pub muted: bool,
    /// Whether the page shows native controls.
    pub controls: bool,
}

/// Video, audio, canvas, iframe, embed, or object.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Media {
    /// Action that toggles playback.
    pub action_id: Option<ActionId>,
    /// Element kind.
    pub kind: MediaKind,
    /// Accessible label or caption.
    pub label: String,
    /// Primary source URL.
    pub source_url: String,
    /// Poster image URL.
    pub poster_url: String,
    /// All source candidates.
    pub sources: Vec<MediaSource>,
    /// Width in pixels.
    pub width: Option<u32>,
    /// Height in pixels.
    pub height: Option<u32>,
    /// Playback state.
    pub state: MediaState,
    /// Captured pixels for terminal graphics.
    pub preview: Option<ImagePreview>,
}

/// Kind of form control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ControlKind {
    /// A button.
    #[default]
    Button,
    /// Single-line text entry.
    TextInput,
    /// Password entry; the value is never shown.
    Password,
    /// Multi-line text entry.
    TextArea,
    /// A checkbox or switch.
    Checkbox,
    /// A radio button.
    Radio,
    /// A select or combobox.
    Select,
    /// Anything else that is clickable.
    Other,
}

/// A form control.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Control {
    /// Action that targets the control in the browser.
    pub action_id: Option<ActionId>,
    /// Kind of control.
    pub kind: ControlKind,
    /// Accessible label.
    pub label: String,
    /// Current value.
    pub value: String,
    /// Placeholder text.
    pub placeholder: String,
    /// Checked state of a checkbox or radio button.
    pub checked: Option<bool>,
    /// Option labels of a select.
    pub options: Vec<String>,
    /// Whether the control is disabled.
    pub disabled: bool,
}

/// Inline image/thumbnail payload captured by the browser backend.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImagePreview {
    /// MIME type for the payload, usually `image/png`.
    pub mime_type: String,
    /// Encoded image bytes.
    pub data: Vec<u8>,
    /// Pixel width of the payload, when known.
    pub width: Option<u32>,
    /// Pixel height of the payload, when known.
    pub height: Option<u32>,
}

impl ImagePreview {
    /// Returns true when this preview contains bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Return dimensions encoded in a supported image payload.
    #[must_use]
    pub fn intrinsic_dimensions(&self) -> Option<(u32, u32)> {
        if self.mime_type != "image/png" {
            return None;
        }
        png_dimensions(&self.data)
    }
}

fn png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    const PNG_HEADER_LENGTH: usize = 24;
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < PNG_HEADER_LENGTH
        || data.get(..8) != Some(PNG_SIGNATURE)
        || data.get(12..16) != Some(b"IHDR")
    {
        return None;
    }
    let width = u32::from_be_bytes(data.get(16..20)?.try_into().ok()?);
    let height = u32::from_be_bytes(data.get(20..24)?.try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// Where one piece of a link's text is, `(block, run_index)` (see
/// [`PageLink::run_index`]), and the link's number.
pub type LinkOccurrence = ((BlockId, Option<usize>), u32);

/// A numbered link of a page (see [`SemanticPage::links`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLink {
    /// One-based number.
    pub id: u32,
    /// Block holding the link.
    pub block: BlockId,
    /// Index of the inline run holding the link, when it is inline.
    pub run_index: Option<usize>,
    /// Link text.
    pub text: String,
    /// Target URL.
    pub url: String,
    /// Action that activates the link.
    pub action_id: Option<ActionId>,
}

/// A numbered form control of a page (see [`SemanticPage::controls`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageControl {
    /// One-based number.
    pub id: u32,
    /// Block holding the control.
    pub block: BlockId,
    /// Accessible label.
    pub label: String,
    /// Action that targets the control.
    pub action_id: Option<ActionId>,
}

struct LinkTarget {
    text: String,
    url: String,
    action_id: Option<ActionId>,
}

/// Removes terminal-dangerous control characters from web content.
#[must_use]
pub fn sanitize_terminal_text(input: &str) -> String {
    input
        .chars()
        .filter(|ch| matches!(ch, '\n' | '\t') || !ch.is_control())
        .collect()
}

/// Spells out what a terminal would act on or not show.
///
/// For text whose reader should see all of it (a page's console): control characters as `\x1b`
/// or `\u{9b}`; direction marks, line and paragraph separators, zero-width spaces and tag
/// characters as `\u{202e}`. Line breaks (also CR LF, as LF) and tabs stay.
///
/// The result has at most `max_bytes` bytes. The second value is how many bytes of `input` it
/// leaves out.
#[must_use]
pub fn escape_terminal_text(input: &str, max_bytes: usize) -> (String, usize) {
    let mut out = String::with_capacity(input.len().min(max_bytes));
    for (at, ch) in input.char_indices() {
        let start = out.len();
        match ch {
            '\r' if input[at + 1..].starts_with('\n') => {}
            '\n' | '\t' => out.push(ch),
            '\0'..='\x1f' | '\x7f' => {
                let _ = write!(out, "\\x{:02x}", u32::from(ch));
            }
            _ if ch.is_control() || is_invisible(ch) => out.extend(ch.escape_unicode()),
            _ => out.push(ch),
        }
        if out.len() > max_bytes {
            out.truncate(start);
            return (out, input.len() - at);
        }
    }
    (out, 0)
}

/// Whether `ch` reorders or breaks the text around it, or stands in it unseen. (Joiners do
/// not count: scripts and emoji need them.)
const fn is_invisible(ch: char) -> bool {
    matches!(ch,
        '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// Replaces every control character with spaces, keeping byte offsets.
///
/// Each control character (newlines and tabs included) becomes as many
/// spaces as its UTF-8 length, for text whose clusters are addressed by byte
/// ranges, such as the runs of a cell layout.
#[must_use]
pub fn mask_terminal_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
        } else {
            out.push(ch);
        }
    }
    out
}

/// Sanitizes every text-bearing field in a page.
#[must_use]
pub fn sanitize_page(page: &SemanticPage) -> SemanticPage {
    let mut page = page.clone();
    page.sanitize();
    page
}

/// In-place sanitization of every text field.
trait Sanitize {
    fn sanitize(&mut self);
}

impl Sanitize for String {
    fn sanitize(&mut self) {
        if self
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
        {
            *self = sanitize_terminal_text(self);
        }
    }
}

impl<T: Sanitize> Sanitize for Vec<T> {
    fn sanitize(&mut self) {
        self.iter_mut().for_each(Sanitize::sanitize);
    }
}

impl<T: Sanitize> Sanitize for Option<T> {
    fn sanitize(&mut self) {
        if let Some(value) = self {
            value.sanitize();
        }
    }
}

impl Sanitize for SemanticPage {
    fn sanitize(&mut self) {
        self.url.sanitize();
        self.title.sanitize();
        self.blocks.sanitize();
        self.notice.sanitize();
    }
}

impl Sanitize for PageNotice {
    fn sanitize(&mut self) {
        self.title.sanitize();
        self.detail.sanitize();
    }
}

impl Sanitize for Block {
    fn sanitize(&mut self) {
        self.containers.sanitize();
        match &mut self.kind {
            BlockKind::Heading { runs, .. }
            | BlockKind::Paragraph { runs }
            | BlockKind::Disclosure { runs, .. } => runs.sanitize(),
            BlockKind::Code { text, language } => {
                text.sanitize();
                language.sanitize();
            }
            BlockKind::Table(table) => {
                table.caption.sanitize();
                for row in &mut table.rows {
                    for cell in &mut row.cells {
                        cell.runs.sanitize();
                    }
                }
            }
            BlockKind::Rule => {}
            BlockKind::Image(image) => {
                image.alt.sanitize();
                image.url.sanitize();
                image.link.sanitize();
            }
            BlockKind::Media(media) => {
                media.label.sanitize();
                media.source_url.sanitize();
                media.poster_url.sanitize();
                for source in &mut media.sources {
                    source.url.sanitize();
                    source.mime_type.sanitize();
                    source.media.sanitize();
                }
            }
            BlockKind::Control(control) => {
                control.label.sanitize();
                control.value.sanitize();
                control.placeholder.sanitize();
                control.options.sanitize();
            }
        }
    }
}

impl Sanitize for Container {
    fn sanitize(&mut self) {
        if let Self::ListItem { marker, .. } = self {
            marker.sanitize();
        }
    }
}

impl Sanitize for TextRun {
    fn sanitize(&mut self) {
        self.text.sanitize();
        self.link.sanitize();
    }
}

impl Sanitize for Link {
    fn sanitize(&mut self) {
        self.url.sanitize();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Block, BlockId, BlockKind, Container, Control, ControlKind, ImagePreview, SemanticPage,
        SemanticRegion, Table, TableCell, TableRow, TextRun, TextStyle, escape_terminal_text,
        mask_terminal_controls, sanitize_page, sanitize_terminal_text,
    };

    #[test]
    fn masking_controls_keeps_byte_offsets() {
        let text = "a\u{1b}[2Jb\u{9b}c\td";
        let masked = mask_terminal_controls(text);
        assert_eq!(masked.len(), text.len());
        assert_eq!(masked, "a [2Jb  c d");
        assert!(!masked.chars().any(char::is_control));
    }

    #[test]
    fn reads_intrinsic_png_dimensions() {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend_from_slice(&37_u32.to_be_bytes());
        data.extend_from_slice(&19_u32.to_be_bytes());
        let preview = ImagePreview {
            mime_type: "image/png".to_string(),
            data,
            width: Some(1),
            height: Some(1),
        };
        assert_eq!(preview.intrinsic_dimensions(), Some((37, 19)));
    }

    #[test]
    fn escaped_text_shows_what_a_terminal_would_act_on() {
        let all = |text: &str| escape_terminal_text(text, usize::MAX).0;
        assert_eq!(all("a\r\nb\tc\rd"), "a\nb\tc\\x0dd");
        assert_eq!(all("\u{1b}[2J\0\u{7f}\u{9b}"), "\\x1b[2J\\x00\\x7f\\u{9b}");
        assert_eq!(
            all("a\u{202e}b\u{200b}\u{2028}"),
            "a\\u{202e}b\\u{200b}\\u{2028}"
        );
        // Joiners and letters of all scripts stay.
        let kept = "e\u{301} \u{1f469}\u{200d}\u{1f4bb} \u{645}\u{200c}\u{627} \u{65e5}";
        assert_eq!(all(kept), kept);
        // An escape is left out as a whole.
        assert_eq!(escape_terminal_text("ab\u{1b}cd", 5), ("ab".to_string(), 3));
        assert_eq!(
            escape_terminal_text("ab\u{1b}cd", 6),
            ("ab\\x1b".to_string(), 2)
        );
        assert_eq!(escape_terminal_text("ab", 2), ("ab".to_string(), 0));
    }

    #[test]
    fn strips_escape_characters() {
        assert_eq!(sanitize_terminal_text("hello\u{1b}[31m"), "hello[31m");
        assert_eq!(sanitize_terminal_text("a\r\nb\tc"), "a\nb\tc");
    }

    #[test]
    fn sanitizes_nested_text() {
        let page = SemanticPage {
            title: "t\u{1b}".to_string(),
            blocks: vec![
                Block::new(
                    BlockId(1),
                    BlockKind::Paragraph {
                        runs: vec![TextRun::link("x\u{7}", "https://e/\u{1b}")],
                    },
                )
                .in_containers(vec![Container::ListItem {
                    item: BlockId(9),
                    marker: "\u{1b}1.".to_string(),
                }]),
                Block::new(
                    BlockId(2),
                    BlockKind::Table(Table {
                        caption: vec![TextRun::plain("c\u{1b}")],
                        rows: vec![TableRow {
                            header: false,
                            cells: vec![TableCell {
                                runs: vec![TextRun::plain("v\u{1b}")],
                                ..TableCell::default()
                            }],
                        }],
                    }),
                ),
            ],
            ..SemanticPage::default()
        };
        let clean = sanitize_page(&page);
        let json = serde_json::to_string(&clean).unwrap();
        assert!(
            !json.contains("\\u001b") && !json.contains("\\u0007"),
            "{json}"
        );
    }

    #[test]
    fn page_round_trips_through_json() {
        let page = SemanticPage {
            url: "https://example.com".to_string(),
            blocks: vec![
                Block::new(BlockId(1), BlockKind::heading(1, "Title"))
                    .in_region(SemanticRegion::Main),
                Block::new(
                    BlockId(2),
                    BlockKind::Paragraph {
                        runs: vec![
                            TextRun::styled("bold", TextStyle::STRONG.with(TextStyle::EMPHASIS)),
                            TextRun::link(" link", "https://example.com/a"),
                        ],
                    },
                ),
            ],
            ..SemanticPage::default()
        };
        let json = serde_json::to_string(&page).unwrap();
        assert_eq!(serde_json::from_str::<SemanticPage>(&json).unwrap(), page);
    }

    #[test]
    fn links_and_controls_are_numbered_in_document_order() {
        let page = SemanticPage {
            blocks: vec![
                Block::new(
                    BlockId(1),
                    BlockKind::Paragraph {
                        runs: vec![
                            TextRun::link("one", "https://e/1"),
                            TextRun::plain(" and "),
                            TextRun::link("two", "https://e/2"),
                        ],
                    },
                )
                .in_region(SemanticRegion::Navigation),
                Block::new(
                    BlockId(2),
                    BlockKind::Control(Control {
                        kind: ControlKind::TextInput,
                        label: "Search".to_string(),
                        ..Control::default()
                    }),
                ),
                Block::new(
                    BlockId(3),
                    BlockKind::Paragraph {
                        runs: vec![TextRun::link("three", "https://e/3")],
                    },
                ),
            ],
            ..SemanticPage::default()
        };
        let links = page.links();
        assert_eq!(
            links
                .iter()
                .map(|link| (link.id, link.text.as_str(), link.run_index))
                .collect::<Vec<_>>(),
            [
                (1, "one", Some(0)),
                (2, "two", Some(2)),
                (3, "three", Some(0))
            ]
        );
        let controls = page.controls();
        assert_eq!(controls.len(), 1);
        assert_eq!((controls[0].id, controls[0].block), (1, BlockId(2)));
    }

    #[test]
    fn one_link_element_split_across_blocks_keeps_one_number() {
        let card = |text: &str| TextRun {
            text: text.to_string(),
            style: TextStyle::NORMAL,
            link: Some(super::Link {
                url: "https://e/card".to_string(),
                action_id: Some(trowser_session_models::ActionId::new("a-1")),
            }),
        };
        let page = SemanticPage {
            blocks: vec![
                Block::new(
                    BlockId(1),
                    BlockKind::Paragraph {
                        runs: vec![card("Title")],
                    },
                ),
                Block::new(
                    BlockId(2),
                    BlockKind::Paragraph {
                        runs: vec![card("Text")],
                    },
                ),
                Block::new(
                    BlockId(3),
                    BlockKind::Paragraph {
                        runs: vec![TextRun::link("Other", "https://e/o")],
                    },
                ),
            ],
            ..SemanticPage::default()
        };
        let (links, occurrences) = page.link_occurrences();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].text, "Title Text");
        assert_eq!(
            occurrences,
            [
                ((BlockId(1), Some(0)), 1),
                ((BlockId(2), Some(0)), 1),
                ((BlockId(3), Some(0)), 2)
            ]
        );
    }

    #[test]
    fn style_flags_combine() {
        let style = TextStyle::STRONG.with(TextStyle::CODE);
        assert!(style.contains(TextStyle::STRONG));
        assert!(style.contains(TextStyle::CODE));
        assert!(!style.contains(TextStyle::EMPHASIS));
    }
}
