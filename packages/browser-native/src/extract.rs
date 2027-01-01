//! Semantic extraction over the `bmux_html` DOM.
//!
//! This is the native counterpart of `trowser_browser_cdp`'s `extract.js`: it
//! walks a laid-out document through the engine's [`Dom`], [`StyleEngine`] and
//! [`LayoutEngine`] seams and produces the same [`SemanticPage`] shape (keyed
//! leaf blocks with container paths, landmark regions, inline runs with
//! links), so terminal rendering and fixtures treat both backends alike.
//!
//! Layout follows what the engine displays: inline-level content becomes text
//! runs, block-level elements split paragraphs (text directly inside a block
//! container becomes an anonymous paragraph), and whitespace is collapsed
//! across the whole paragraph as CSS does, never per text node.
//!
//! Block and action ids live in [`TabIds`], keyed by DOM node, so they stay
//! stable across extractions of the same document.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use bmux_html::models::{CellRect, LayoutSnapshot, NodeId, TextRunKind};
use bmux_html::{NodeKind, Page};
use trowser_render::{
    Block, BlockId, BlockKind, BlockLayout, Container, Control, ControlKind, Image, Link, Media,
    MediaKind, MediaSource, MediaState, SemanticPage, SemanticRegion, Table, TableCell, TableRow,
    TextRun, TextStyle, sanitize_page,
};
use trowser_session_models::ActionId;

const MAX_TABLE_ROWS: usize = 400;
const MAX_SELECT_OPTIONS: usize = 50;
/// Elements nested deeper than this are not walked (bounds recursion).
const MAX_DEPTH: usize = 512;

const SKIP: &[&str] = &[
    "script", "style", "noscript", "template", "head", "meta", "link", "title", "datalist",
    "option", "optgroup", "track", "source", "param", "map", "area",
];
const MEDIA: &[&str] = &["video", "audio", "canvas", "iframe", "embed", "object"];
const BLOCK_TAGS: &[&str] = &[
    "p",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "menu",
    "dl",
    "pre",
    "table",
    "blockquote",
    "figure",
    "hr",
    "details",
    "section",
    "article",
    "nav",
    "aside",
    "header",
    "footer",
    "main",
    "form",
    "fieldset",
];
const CONTROL_ROLES: &[&str] = &[
    "button",
    "checkbox",
    "radio",
    "switch",
    "textbox",
    "searchbox",
    "combobox",
    "menuitemcheckbox",
    "menuitemradio",
    "slider",
    "spinbutton",
];
const LABELABLE: &[&str] = &[
    "input", "select", "textarea", "button", "meter", "output", "progress",
];

/// What an action id targets in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionTarget {
    /// A link to a resolved URL.
    Link {
        /// The link element.
        node: NodeId,
        /// The resolved URL.
        url: String,
    },
    /// A form control.
    Control(NodeId),
    /// A `<details>` summary; activating it toggles the details element.
    Disclosure {
        /// The details element.
        details: NodeId,
    },
    /// A playable media element.
    Media(NodeId),
}

/// Ids handed out for one document, stable across its extractions.
#[derive(Debug, Default, Clone)]
pub struct TabIds {
    blocks: BTreeMap<NodeId, u32>,
    next_block: u32,
    actions: BTreeMap<NodeId, ActionId>,
    targets: BTreeMap<String, ActionTarget>,
    next_action: u32,
}

impl TabIds {
    fn block(&mut self, node: NodeId) -> BlockId {
        let next = &mut self.next_block;
        BlockId(*self.blocks.entry(node).or_insert_with(|| {
            *next += 1;
            *next
        }))
    }

    fn action(&mut self, node: NodeId, target: ActionTarget) -> ActionId {
        let next = &mut self.next_action;
        let id = self
            .actions
            .entry(node)
            .or_insert_with(|| {
                *next += 1;
                ActionId::new(format!("a-{next}"))
            })
            .clone();
        self.targets.insert(id.as_str().to_string(), target);
        id
    }

    /// What `action` targets, when it was handed out for this document.
    #[must_use]
    pub fn target(&self, action: &ActionId) -> Option<&ActionTarget> {
        self.targets.get(action.as_str())
    }
}

/// How layout cells map to CSS pixels in block geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellSize {
    /// Width of one cell in CSS pixels.
    pub width: f64,
    /// Height of one cell in CSS pixels.
    pub height: f64,
}

impl Default for CellSize {
    fn default() -> Self {
        Self {
            width: 8.0,
            height: 16.0,
        }
    }
}

/// What extraction reads from the layout it extracts: the cell size block
/// geometry is scaled by, and facts the engine paints but may not report
/// through computed values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageGeometry {
    /// CSS pixels per cell.
    pub cell: CellSize,
    /// Elements the engine painted a list marker for.
    pub marked: BTreeSet<NodeId>,
}

impl PageGeometry {
    /// Geometry for a document laid out as `snapshot` on `cell`-sized cells.
    #[must_use]
    pub fn from_snapshot(snapshot: &LayoutSnapshot, cell: CellSize) -> Self {
        let marked = snapshot
            .runs
            .iter()
            .filter(|run| run.kind == TextRunKind::Marker)
            .flat_map(|run| [run.node, run.context])
            .collect();
        Self { cell, marked }
    }
}

/// The only block of a page with no text content.
const EMPTY_PAGE_TEXT: &str = "No text content was found on this page.";

/// Whether `page` is what extraction produces for a document without text
/// content (often a page that needs features the native engine lacks).
#[must_use]
pub fn page_is_empty(page: &SemanticPage) -> bool {
    matches!(page.blocks.as_slice(), [block] if block.plain_text() == EMPTY_PAGE_TEXT)
}

/// Extract the semantic page of a laid-out document.
///
/// `page` must have been laid out (block geometry and the visibility checks
/// read its latest layout). `resolve` turns an attribute URL into an absolute
/// one against the document base. Every text field is sanitized.
pub fn extract_page(
    page: &mut dyn Page,
    resolve: &dyn Fn(&str) -> String,
    ids: &mut TabIds,
    geometry: &PageGeometry,
) -> SemanticPage {
    profiling::scope!("native_extract_page");
    let url = page.base_url().to_string();
    let mut walker = Walker {
        page,
        resolve,
        ids,
        cell: geometry.cell,
        marked: &geometry.marked,
        styles: BTreeMap::new(),
        shared_styles: BTreeMap::new(),
        blocks: Vec::new(),
        body_font_px: 16.0,
        base_url: url.clone(),
    };
    let title = walker.document_title();
    if let Some(body) = walker.body() {
        walker.body_font_px = walker.style(body).font_size_px.unwrap_or(16.0);
        let ctx = Ctx {
            region: SemanticRegion::Unknown,
            containers: Vec::new(),
            link: None,
            depth: 0,
        };
        walker.block(body, &ctx);
    }
    let mut blocks = walker.blocks;
    if blocks.is_empty() {
        blocks.push(Block::new(
            BlockId(0),
            BlockKind::paragraph(EMPTY_PAGE_TEXT),
        ));
    }
    sanitize_page(&SemanticPage {
        url,
        title,
        blocks,
        ..SemanticPage::default()
    })
}

/// The computed style properties extraction reads.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about one element's computed style"
)]
#[derive(Debug, Clone, Default)]
struct Style {
    display: String,
    visibility: String,
    overflow_hidden: bool,
    positioned: bool,
    clipped: bool,
    bold: bool,
    italic: bool,
    monospace: bool,
    strike: bool,
    font_size_px: Option<f64>,
    preformatted: bool,
    flex_row: bool,
    grid_columns: usize,
    space_before: Space,
    space_after: Space,
}

/// Whether there is space at a side of an inline element.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Space {
    #[default]
    No,
    Yes,
    /// A margin is a share of what is around the element: its layout tells.
    Laid,
}

/// Elements that have the same [`Style`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum StyleKey {
    /// Those with this `StyleEngine::style_identity`.
    Identity(u64),
    /// One element.
    Node(NodeId),
}

const BEFORE: [&str; 3] = ["margin-left", "padding-left", "border-left-width"];
const AFTER: [&str; 3] = ["margin-right", "padding-right", "border-right-width"];

#[derive(Debug, Clone)]
struct Ctx {
    region: SemanticRegion,
    containers: Vec<Container>,
    link: Option<Link>,
    depth: usize,
}

impl Ctx {
    fn with_container(&self, container: Container) -> Self {
        let mut ctx = self.clone();
        ctx.containers.push(container);
        ctx
    }
}

/// One piece of inline content before normalization.
#[derive(Debug, Clone)]
struct RawRun {
    text: String,
    style: u8,
    link: Option<Link>,
    pre: bool,
    hard: bool,
    separator: bool,
}

impl RawRun {
    fn text(text: impl Into<String>, style: u8, link: Option<Link>) -> Self {
        Self {
            text: text.into(),
            style,
            link,
            pre: false,
            hard: false,
            separator: false,
        }
    }
}

/// Inline content gathered for one paragraph.
#[derive(Debug, Default)]
struct Acc {
    runs: Vec<RawRun>,
    deferred: Vec<Block>,
    pre: bool,
    /// The first and last elements that contributed text (for geometry).
    first: Option<NodeId>,
    last: Option<NodeId>,
    /// Whether text came straight from the anchor's own text nodes.
    own_text: bool,
}

struct Walker<'a> {
    page: &'a mut dyn Page,
    resolve: &'a dyn Fn(&str) -> String,
    ids: &'a mut TabIds,
    cell: CellSize,
    marked: &'a BTreeSet<NodeId>,
    styles: BTreeMap<NodeId, Rc<Style>>,
    shared_styles: BTreeMap<StyleKey, Rc<Style>>,
    blocks: Vec<Block>,
    body_font_px: f64,
    base_url: String,
}

fn collapse(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_px(value: &str) -> Option<f64> {
    value.trim().strip_suffix("px")?.trim().parse().ok()
}

impl Walker<'_> {
    // ---- DOM helpers -------------------------------------------------------

    fn tag(&self, node: NodeId) -> String {
        self.page.tag_name(node).unwrap_or_default()
    }

    fn attr(&self, node: NodeId, name: &str) -> Option<String> {
        self.page.attribute(node, name)
    }

    fn has_attr(&self, node: NodeId, name: &str) -> bool {
        self.page.attribute(node, name).is_some()
    }

    fn role(&self, node: NodeId) -> String {
        self.attr(node, "role").unwrap_or_default().to_lowercase()
    }

    fn is_element(&self, node: NodeId) -> bool {
        self.page.kind(node) == Some(NodeKind::Element)
    }

    fn element_children(&self, node: NodeId) -> Vec<NodeId> {
        self.page
            .children(node)
            .into_iter()
            .filter(|&child| self.is_element(child))
            .collect()
    }

    fn descendants(&self, node: NodeId, selector: &str) -> Vec<NodeId> {
        self.page
            .query_selector_all_in(node, selector)
            .unwrap_or_default()
    }

    fn closest_ancestor(&self, node: NodeId, tags: &[&str]) -> Option<NodeId> {
        let mut current = self.page.parent(node);
        while let Some(at) = current {
            if tags.contains(&self.tag(at).as_str()) {
                return Some(at);
            }
            current = self.page.parent(at);
        }
        None
    }

    fn body(&self) -> Option<NodeId> {
        let document = self.page.document();
        let html = self
            .element_children(document)
            .into_iter()
            .find(|&node| self.tag(node) == "html")?;
        self.element_children(html)
            .into_iter()
            .find(|&node| matches!(self.tag(node).as_str(), "body" | "frameset"))
    }

    fn document_title(&self) -> String {
        self.page
            .query_selector_all("title")
            .ok()
            .and_then(|titles| titles.first().copied())
            .map_or_default(|title| collapse(&self.page.text_content(title)))
    }

    fn href(&self, value: &str) -> String {
        if value.starts_with('#') {
            let base = self.base_url.split('#').next().unwrap_or_default();
            return format!("{base}{value}");
        }
        (self.resolve)(value.trim())
    }

    // ---- style -------------------------------------------------------------

    /// A property as the style has it (sizes and margins too: see [`Self::laid_px`]).
    fn property(&mut self, node: NodeId, name: &str) -> String {
        let mut value = self
            .page
            .property_before_layout(node, name)
            .unwrap_or_default();
        value.make_ascii_lowercase();
        value
    }

    /// Several of them.
    fn properties<const N: usize>(&mut self, node: NodeId, names: [&str; N]) -> [String; N] {
        let values = self.page.properties_before_layout(node, &names);
        let mut values = values.into_iter().map(|mut value| {
            value.make_ascii_lowercase();
            value
        });
        std::array::from_fn(|_| values.next().unwrap_or_default())
    }

    /// A size or a margin as the element was laid out with.
    fn laid_px(&mut self, node: NodeId, name: &str) -> Option<f64> {
        parse_px(&self.page.property_as_laid_out(node, name)?)
    }

    fn style(&mut self, node: NodeId) -> Rc<Style> {
        if let Some(style) = self.styles.get(&node) {
            return Rc::clone(style);
        }
        // (Most elements share their style with others.)
        let key = self
            .page
            .style_identity(node)
            .map_or(StyleKey::Node(node), StyleKey::Identity);
        let style = if let Some(style) = self.shared_styles.get(&key) {
            Rc::clone(style)
        } else {
            let style = Rc::new(self.read_style(node));
            self.shared_styles.insert(key, Rc::clone(&style));
            style
        };
        self.styles.insert(node, Rc::clone(&style));
        style
    }

    fn read_style(&mut self, node: NodeId) -> Style {
        let [
            display,
            visibility,
            overflow_x,
            overflow_y,
            position,
            weight,
            slope,
            family,
            lines,
            size,
            collapse,
        ] = self.properties(
            node,
            [
                "display",
                "visibility",
                "overflow-x",
                "overflow-y",
                "position",
                "font-weight",
                "font-style",
                "font-family",
                "text-decoration-line",
                "font-size",
                "white-space-collapse",
            ],
        );
        let overflow_hidden = [overflow_x, overflow_y]
            .iter()
            .any(|value| !matches!(value.as_str(), "visible" | ""));
        let positioned = matches!(position.as_str(), "absolute" | "fixed");
        let clipped = positioned && is_clipped(&self.property(node, "clip"));
        let bold = weight.parse::<f64>().is_ok_and(|weight| weight >= 600.0)
            || matches!(weight.as_str(), "bold" | "bolder");
        let preformatted = if collapse.is_empty() {
            self.property(node, "white-space").starts_with("pre")
        } else {
            collapse.starts_with("preserve") || collapse == "break-spaces"
        };
        // Engines that do not serialize `font-family` still report whether one was requested.
        let monospace = if family.is_empty() {
            self.page
                .computed_style(node)
                .is_some_and(|style| style.text.monospace)
        } else {
            family.contains("mono")
        };
        let flex_row = display.ends_with("flex")
            && !self.property(node, "flex-direction").starts_with("column");
        let grid_columns = if display.ends_with("grid") {
            let columns = self.property(node, "grid-template-columns");
            if columns == "none" {
                0
            } else {
                grid_tracks(&columns)
            }
        } else {
            0
        };
        let inline = display.starts_with("inline");
        let [space_before, space_after] = [BEFORE, AFTER].map(|names| {
            if inline {
                self.space(node, names)
            } else {
                Space::No
            }
        });
        Style {
            display,
            visibility,
            overflow_hidden,
            positioned,
            clipped,
            bold,
            italic: slope.starts_with("italic") || slope.starts_with("oblique"),
            monospace,
            strike: lines.contains("line-through"),
            font_size_px: parse_px(&size),
            preformatted,
            flex_row,
            grid_columns,
            space_before,
            space_after,
        }
    }

    fn space(&mut self, node: NodeId, names: [&str; 3]) -> Space {
        let mut sum = 0.0;
        for (name, value) in names.into_iter().zip(self.properties(node, names)) {
            if name.starts_with("margin") && value != "auto" && parse_px(&value).is_none() {
                return Space::Laid;
            }
            sum += parse_px(&value).unwrap_or_default();
        }
        if sum >= 4.0 { Space::Yes } else { Space::No }
    }

    fn has_space(&mut self, node: NodeId, space: Space, names: [&str; 3]) -> bool {
        match space {
            Space::No => false,
            Space::Yes => true,
            Space::Laid => {
                names
                    .iter()
                    .filter_map(|name| self.laid_px(node, name))
                    .sum::<f64>()
                    >= 4.0
            }
        }
    }

    /// Whether an element was laid out as at most one pixel wide and high.
    fn is_tiny(&mut self, node: NodeId) -> bool {
        ["width", "height"]
            .iter()
            .all(|name| self.laid_px(node, name).is_some_and(|value| value <= 1.0))
    }

    fn style_flags(&mut self, node: NodeId, inherited: u8) -> u8 {
        let mut flags = inherited;
        let tag = self.tag(node);
        let style = self.style(node);
        if matches!(tag.as_str(), "b" | "strong") || style.bold {
            flags |= TextStyle::STRONG.0;
        }
        if matches!(tag.as_str(), "em" | "i" | "cite" | "var") || style.italic {
            flags |= TextStyle::EMPHASIS.0;
        }
        if matches!(tag.as_str(), "code" | "kbd" | "samp" | "tt") || style.monospace {
            flags |= TextStyle::CODE.0;
        }
        if matches!(tag.as_str(), "s" | "del" | "strike") || style.strike {
            flags |= TextStyle::STRIKE.0;
        }
        if tag == "mark" {
            flags |= TextStyle::MARK.0;
        }
        // Text set noticeably smaller than the body is secondary.
        if style
            .font_size_px
            .is_some_and(|size| size < self.body_font_px * 0.85)
        {
            flags |= TextStyle::MUTED.0;
        }
        flags
    }

    fn is_inline_level(&mut self, node: NodeId) -> bool {
        let style = self.style(node);
        style.display.starts_with("inline") || style.display == "ruby"
    }

    /// Whether a positioned element sits entirely above or left of the page.
    /// Engines that lay out in CSS px report where the box really is (the
    /// cell grid clamps negative offsets to the first column); otherwise the
    /// computed insets tell.
    fn offscreen(&mut self, node: NodeId) -> bool {
        self.page.node_rect_px_as_laid_out(node).map_or_else(
            || {
                ["left", "top"].iter().any(|name| {
                    parse_px(&self.property(node, name)).is_some_and(|value| value <= -500.0)
                })
            },
            |[x, y, width, height]| x + width <= 0.0 || y + height <= 0.0,
        )
    }

    fn preformatted(&mut self, node: NodeId) -> bool {
        self.style(node).preformatted
    }

    fn hidden(&mut self, node: NodeId) -> bool {
        if !self.is_element(node) {
            return false;
        }
        let tag = self.tag(node);
        if SKIP.contains(&tag.as_str()) {
            return true;
        }
        if self.has_attr(node, "hidden")
            || self.attr(node, "aria-hidden").as_deref() == Some("true")
            || self.has_attr(node, "inert")
        {
            return true;
        }
        let style = self.style(node);
        if style.display == "none" {
            return true;
        }
        if matches!(style.visibility.as_str(), "hidden" | "collapse") {
            // A visible descendant can override.
            let descendants = self.descendants(node, "*");
            return !descendants
                .into_iter()
                .any(|child| self.style(child).visibility == "visible");
        }
        if style.display == "contents" {
            return false;
        }
        // Visually hidden (screen-reader only) content is not shown.
        if style.clipped {
            return true;
        }
        if (style.overflow_hidden || (tag != "img" && self.page.children(node).is_empty()))
            && self.is_tiny(node)
        {
            return true;
        }
        // Positioned far off the page (skip links, off-canvas menus).
        style.positioned && self.offscreen(node)
    }

    // ---- geometry ----------------------------------------------------------

    /// A node's box from the latest layout. Elements without a box of their
    /// own (table rows) report the union of their children's boxes.
    fn rect(&self, node: NodeId) -> Option<CellRect> {
        self.rect_within(node, 0)
    }

    fn rect_within(&self, node: NodeId, depth: usize) -> Option<CellRect> {
        if let Some(rect) = self.page.node_rect(node) {
            return Some(rect);
        }
        if depth >= 3 {
            return None;
        }
        self.element_children(node)
            .into_iter()
            .filter_map(|child| self.rect_within(child, depth + 1))
            .reduce(union)
    }

    fn to_layout(&self, rect: CellRect) -> BlockLayout {
        BlockLayout {
            x: f64::from(rect.col) * self.cell.width,
            y: f64::from(rect.row) * self.cell.height,
            width: f64::from(rect.width) * self.cell.width,
            height: f64::from(rect.height) * self.cell.height,
        }
    }

    fn layout_of(&self, node: NodeId) -> Option<BlockLayout> {
        self.rect(node).map(|rect| self.to_layout(rect))
    }

    fn range_layout(&self, first: NodeId, last: NodeId) -> Option<BlockLayout> {
        let a = self.rect(first)?;
        let b = self.rect(last).unwrap_or(a);
        Some(self.to_layout(union(a, b)))
    }

    fn is_big_image(&self, node: NodeId) -> bool {
        let size = self.rect(node).map_or_else(
            || {
                let attr = |name| {
                    self.attr(node, name)
                        .and_then(|value| value.trim().parse::<f64>().ok())
                        .unwrap_or(0.0)
                };
                (attr("width"), attr("height"))
            },
            |rect| {
                (
                    f64::from(rect.width) * self.cell.width,
                    f64::from(rect.height) * self.cell.height,
                )
            },
        );
        size.0 >= 64.0 && size.1 >= 40.0
    }

    // ---- text --------------------------------------------------------------

    /// Rendered text of an element (`innerText`, roughly): hidden subtrees
    /// are skipped and `<br>` and block boundaries break lines.
    fn inner_text(&mut self, node: NodeId) -> String {
        let mut out = String::new();
        self.inner_text_into(node, &mut out, 0);
        out
    }

    fn inner_text_into(&mut self, node: NodeId, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in self.page.children(node) {
            match self.page.kind(child) {
                Some(NodeKind::Text) => out.push_str(&self.page.text_content(child)),
                Some(NodeKind::Element) => {
                    if self.hidden(child) {
                        continue;
                    }
                    if self.tag(child) == "br" {
                        out.push('\n');
                        continue;
                    }
                    let block = !self.is_inline_level(child);
                    if block && !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    self.inner_text_into(child, out, depth + 1);
                    if block && !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                _ => {}
            }
        }
    }

    fn labelled_by(&mut self, node: NodeId) -> String {
        let ids = self.attr(node, "aria-labelledby").unwrap_or_default();
        let targets = ids
            .split_whitespace()
            .filter_map(|id| self.page.element_by_id(id))
            .collect::<Vec<_>>();
        let text = targets
            .into_iter()
            .map(|target| self.inner_text(target))
            .collect::<Vec<_>>()
            .join(" ");
        collapse(&text)
    }

    /// Accessible name of an element whose own text is empty (icon links).
    fn icon_name(&mut self, node: NodeId) -> String {
        let direct = collapse(&self.attr(node, "aria-label").unwrap_or_default());
        if !direct.is_empty() {
            return direct;
        }
        let labelled = self.labelled_by(node);
        if !labelled.is_empty() {
            return labelled;
        }
        if let Some(img) = self.descendants(node, "img[alt]").first() {
            let alt = collapse(&self.attr(*img, "alt").unwrap_or_default());
            if !alt.is_empty() {
                return alt;
            }
        }
        if let Some(title) = self.descendants(node, "svg title").first() {
            let text = collapse(&self.page.text_content(*title));
            if !text.is_empty() {
                return text;
            }
        }
        self.descendants(node, "svg[aria-label]")
            .first()
            .map_or_default(|svg| collapse(&self.attr(*svg, "aria-label").unwrap_or_default()))
    }

    // ---- regions -----------------------------------------------------------

    fn region_of(&self, node: NodeId, inherited: SemanticRegion) -> SemanticRegion {
        let tag = self.tag(node);
        let role = self.role(node);
        if tag == "main" || role == "main" {
            return SemanticRegion::Main;
        }
        if tag == "article" || role == "article" {
            return if inherited == SemanticRegion::Unknown {
                SemanticRegion::Main
            } else {
                inherited
            };
        }
        if tag == "nav" || role == "navigation" {
            return SemanticRegion::Navigation;
        }
        if tag == "aside" || role == "complementary" {
            return SemanticRegion::Aside;
        }
        let sectioning = self
            .closest_ancestor(node, &["article", "aside", "main", "nav", "section"])
            .is_some();
        if (tag == "header" && !sectioning) || role == "banner" {
            return SemanticRegion::Header;
        }
        if (tag == "footer" && !sectioning) || role == "contentinfo" {
            return SemanticRegion::Footer;
        }
        inherited
    }

    // ---- classification ----------------------------------------------------

    fn is_control(&self, node: NodeId) -> bool {
        let tag = self.tag(node);
        match tag.as_str() {
            "input" => !self
                .attr(node, "type")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")),
            "button" | "select" | "textarea" => true,
            _ => {
                CONTROL_ROLES.contains(&self.role(node).as_str())
                    || self
                        .attr(node, "contenteditable")
                        .is_some_and(|value| !value.eq_ignore_ascii_case("false"))
            }
        }
    }

    fn is_block_level(&mut self, node: NodeId) -> bool {
        self.own_block_level(node)
            .unwrap_or_else(|| self.contains_block_level(node))
    }

    /// Whether `node` is block level itself; `None` for `display: contents`, where what is
    /// inside tells.
    fn own_block_level(&mut self, node: NodeId) -> Option<bool> {
        let tag = self.tag(node);
        if BLOCK_TAGS.contains(&tag.as_str()) || matches!(tag.as_str(), "li" | "dt" | "dd") {
            return Some(true);
        }
        if self.is_control(node) {
            return Some(!self.is_inline_level(node));
        }
        if matches!(tag.as_str(), "img" | "picture") {
            return Some(self.is_big_image(node));
        }
        if MEDIA.contains(&tag.as_str()) {
            return Some(true);
        }
        if self.style(node).display == "contents" {
            return None;
        }
        Some(!self.is_inline_level(node))
    }

    /// Whether `node` has content of its own (not an empty decorative box).
    fn has_content(&self, node: NodeId) -> bool {
        !self.page.text_content(node).trim().is_empty()
            || !self
                .descendants(
                    node,
                    "img,input,select,textarea,button,video,audio,canvas,iframe,table",
                )
                .is_empty()
    }

    /// Whether `node` has a block-level child with content, looking through
    /// `display: contents` (with a list, as those nest to any depth).
    fn contains_block_level(&mut self, node: NodeId) -> bool {
        let mut waiting = vec![node];
        while let Some(at) = waiting.pop() {
            for child in self.element_children(at) {
                if self.hidden(child) {
                    continue;
                }
                match self.own_block_level(child) {
                    Some(true) if self.has_content(child) => return true,
                    Some(_) => {}
                    None => waiting.push(child),
                }
            }
        }
        false
    }

    /// A horizontal flex/grid row of short items reads best as one line.
    fn is_inline_row(&mut self, node: NodeId) -> bool {
        let style = self.style(node);
        if !style.flex_row && style.grid_columns <= 1 {
            return false;
        }
        let children = self
            .element_children(node)
            .into_iter()
            .filter(|&child| !self.hidden(child))
            .collect::<Vec<_>>();
        if !(2..=24).contains(&children.len()) {
            return false;
        }
        let rows = children
            .iter()
            .filter_map(|&child| self.rect(child))
            .map(|rect| f64::from(rect.row) * self.cell.height)
            .collect::<Vec<_>>();
        if let Some(top) = rows.iter().copied().reduce(f64::min)
            && rows.iter().any(|&row| row >= top + 24.0)
        {
            return false;
        }
        if collapse(&self.inner_text(node)).chars().count() > 240 {
            return false;
        }
        self.descendants(
            node,
            "p,h1,h2,h3,h4,h5,h6,pre,table,blockquote,ul ul,ol ol,input,select,textarea,video,audio,iframe",
        )
        .is_empty()
    }

    // ---- inline content ----------------------------------------------------

    fn collect_inline(
        &mut self,
        node: NodeId,
        flags: u8,
        link: Option<&Link>,
        acc: &mut Acc,
        ctx: &Ctx,
    ) {
        match self.page.kind(node) {
            Some(NodeKind::Text) => {
                let text = self.page.text_content(node);
                if !text.is_empty() {
                    acc.runs.push(RawRun {
                        pre: acc.pre,
                        ..RawRun::text(text, flags, link.cloned())
                    });
                    acc.own_text = true;
                }
                return;
            }
            Some(NodeKind::Element) => {}
            _ => return,
        }
        if ctx.depth > MAX_DEPTH || self.hidden(node) {
            return;
        }
        let tag = self.tag(node);
        // A label's text names its control; the control block carries it.
        if tag == "label"
            && let Some(control) = self.label_control(node)
            && !self.hidden(control)
        {
            let child_ctx = Ctx {
                depth: ctx.depth + 1,
                ..ctx.clone()
            };
            for child in self.element_children(node) {
                self.collect_inline(child, flags, link, acc, &child_ctx);
            }
            return;
        }
        if tag == "br" {
            acc.runs.push(RawRun {
                hard: true,
                ..RawRun::text("\n", flags, link.cloned())
            });
            return;
        }
        if self.collect_replaced(node, &tag, flags, link, acc, ctx) {
            return;
        }
        let style = self.style(node);
        // Inline neighbours the page separates with margins or padding rather
        // than whitespace get a space.
        if self.has_space(node, style.space_before, BEFORE) {
            acc.runs.push(RawRun::text(" ", flags, None));
        }
        let child_link = match self.attr(node, "href") {
            Some(href) if tag == "a" => Some(self.link_for(node, &href)),
            _ => link.cloned(),
        };
        let child_flags = self.style_flags(node, flags);
        let before = acc.runs.len();
        let block = !self.is_inline_level(node) && style.display != "contents";
        if block {
            acc.runs.push(RawRun::text(" ", flags, link.cloned()));
        }
        let pre = acc.pre;
        acc.pre = pre || style.preformatted;
        let own_text = acc.own_text;
        let child_ctx = Ctx {
            depth: ctx.depth + 1,
            ..ctx.clone()
        };
        for child in self.page.children(node) {
            self.collect_inline(child, child_flags, child_link.as_ref(), acc, &child_ctx);
        }
        acc.own_text = own_text;
        acc.pre = pre;
        if block {
            acc.runs.push(RawRun::text(" ", flags, link.cloned()));
        }
        if self.has_space(node, style.space_after, AFTER) {
            acc.runs.push(RawRun::text(" ", flags, None));
        }
        let added = acc.runs[before..]
            .iter()
            .any(|run| !run.text.trim().is_empty());
        // A link or button whose visible content is only icons gets its
        // accessible name.
        if child_link != link.cloned() && !added {
            let name = self.icon_name(node);
            if !name.is_empty() {
                acc.runs.push(RawRun::text(name, child_flags, child_link));
            }
        }
        if acc.runs[before..]
            .iter()
            .any(|run| !run.text.trim().is_empty())
        {
            acc.first.get_or_insert(node);
            acc.last = Some(node);
        }
    }

    /// Controls, images and media inside inline content: big ones become
    /// blocks placed after the paragraph, a small linked image contributes
    /// its alt text. Returns whether `node` was one of them.
    fn collect_replaced(
        &mut self,
        node: NodeId,
        tag: &str,
        flags: u8,
        link: Option<&Link>,
        acc: &mut Acc,
        ctx: &Ctx,
    ) -> bool {
        if self.is_control(node) {
            let block = self.control_block(node, ctx);
            acc.deferred.push(block);
            return true;
        }
        if matches!(tag, "img" | "picture" | "svg") {
            let img = if tag == "picture" {
                self.descendants(node, "img").first().copied()
            } else {
                Some(node)
            };
            if let Some(img) = img
                && tag != "svg"
            {
                if self.is_big_image(node) {
                    let block = self.image_block(img, ctx, link);
                    acc.deferred.push(block);
                } else if link.is_some() {
                    let alt = collapse(&self.attr(img, "alt").unwrap_or_default());
                    if !alt.is_empty() {
                        acc.runs
                            .push(RawRun::text(format!(" {alt} "), flags, link.cloned()));
                    }
                }
            }
            return true;
        }
        if MEDIA.contains(&tag) {
            let block = self.media_block(node, ctx);
            acc.deferred.push(block);
            return true;
        }
        false
    }

    fn inline_runs(
        &mut self,
        node: NodeId,
        ctx: &Ctx,
        extra_flags: u8,
    ) -> (Vec<TextRun>, Vec<Block>) {
        let mut acc = Acc {
            pre: self.preformatted(node),
            ..Acc::default()
        };
        let flags = self.style_flags(node, extra_flags);
        let child_ctx = Ctx {
            depth: ctx.depth + 1,
            ..ctx.clone()
        };
        for child in self.page.children(node) {
            self.collect_inline(child, flags, ctx.link.as_ref(), &mut acc, &child_ctx);
        }
        (finish_runs(acc.runs), acc.deferred)
    }

    fn link_for(&mut self, node: NodeId, href: &str) -> Link {
        let url = self.href(href);
        let action = self.ids.action(
            node,
            ActionTarget::Link {
                node,
                url: url.clone(),
            },
        );
        Link {
            url,
            action_id: Some(action),
        }
    }

    // ---- blocks ------------------------------------------------------------

    fn emit(&mut self, id: BlockId, kind: BlockKind, ctx: &Ctx, layout: Option<BlockLayout>) {
        self.blocks.push(Block {
            id,
            kind,
            region: ctx.region,
            containers: ctx.containers.clone(),
            layout,
        });
    }

    fn image_block(&mut self, img: NodeId, ctx: &Ctx, link: Option<&Link>) -> Block {
        let alt = collapse(
            &self
                .attr(img, "alt")
                .filter(|alt| !alt.trim().is_empty())
                .or_else(|| self.attr(img, "aria-label"))
                .or_else(|| self.attr(img, "title"))
                .unwrap_or_default(),
        );
        let src = self
            .attr(img, "src")
            .filter(|src| !src.trim().is_empty())
            .or_else(|| {
                self.attr(img, "srcset").and_then(|srcset| {
                    srcset
                        .split(',')
                        .next()
                        .and_then(|candidate| candidate.split_whitespace().next())
                        .map(str::to_string)
                })
            });
        let dimension = |name| {
            self.attr(img, name)
                .and_then(|value| value.trim().parse::<u32>().ok())
                .filter(|&value| value > 0)
        };
        let (width, height) = (dimension("width"), dimension("height"));
        let url = src.map_or_default(|src| self.href(&src));
        let layout = self.layout_of(img);
        Block {
            id: self.ids.block(img),
            kind: BlockKind::Image(Image {
                alt,
                url,
                width,
                height,
                preview: None,
                link: link.cloned(),
            }),
            region: ctx.region,
            containers: ctx.containers.clone(),
            layout,
        }
    }

    /// A media element's source candidates: its own `src` (or `data`),
    /// then its `<source>` children, without duplicates.
    fn media_sources(&self, node: NodeId) -> Vec<MediaSource> {
        let mut sources: Vec<MediaSource> = Vec::new();
        let mut candidates = vec![(
            self.attr(node, "src")
                .or_else(|| self.attr(node, "data"))
                .unwrap_or_default(),
            String::new(),
            String::new(),
        )];
        for source in self.descendants(node, "source") {
            candidates.push((
                self.attr(source, "src").unwrap_or_default(),
                self.attr(source, "type").unwrap_or_default(),
                self.attr(source, "media").unwrap_or_default(),
            ));
        }
        for (url, mime_type, media) in candidates {
            let clean = collapse(&url);
            if clean.is_empty() {
                continue;
            }
            let url = self.href(&clean);
            if !sources.iter().any(|source| source.url == url) {
                sources.push(MediaSource {
                    url,
                    mime_type: collapse(&mime_type),
                    media: collapse(&media),
                });
            }
        }
        sources
    }

    fn media_block(&mut self, node: NodeId, ctx: &Ctx) -> Block {
        let tag = self.tag(node);
        let sources = self.media_sources(node);
        let caption = self
            .closest_ancestor(node, &["figure"])
            .and_then(|figure| self.descendants(figure, "figcaption").first().copied())
            .map(|caption| self.inner_text(caption));
        let label = collapse(
            &self
                .attr(node, "aria-label")
                .or_else(|| self.attr(node, "title"))
                .or(caption)
                .or_else(|| self.attr(node, "name"))
                .unwrap_or_default(),
        );
        let playable = matches!(tag.as_str(), "video" | "audio");
        let kind = media_kind(&tag);
        let dimension = |walker: &Self, name, cells: Option<u32>, cell: f64| {
            walker
                .attr(node, name)
                .and_then(|value| value.trim().parse::<u32>().ok())
                .filter(|&value| value > 0)
                .or_else(|| {
                    cells
                        .filter(|&cells| cells > 0)
                        .and_then(|cells| num_u32(f64::from(cells) * cell))
                })
        };
        let rect = self.rect(node);
        let width = dimension(self, "width", rect.map(|rect| rect.width), self.cell.width);
        let height = dimension(
            self,
            "height",
            rect.map(|rect| rect.height),
            self.cell.height,
        );
        let poster = if tag == "video" {
            self.attr(node, "poster")
                .map_or_default(|poster| self.href(&collapse(&poster)))
        } else {
            String::new()
        };
        let action_id = playable.then(|| self.ids.action(node, ActionTarget::Media(node)));
        Block {
            id: self.ids.block(node),
            kind: BlockKind::Media(Media {
                action_id,
                kind,
                label,
                source_url: sources.first().map_or_default(|source| source.url.clone()),
                poster_url: poster,
                sources,
                width,
                height,
                state: MediaState {
                    duration_seconds: None,
                    current_time_seconds: None,
                    paused: playable,
                    muted: playable && self.has_attr(node, "muted"),
                    controls: playable && self.has_attr(node, "controls"),
                },
                preview: None,
            }),
            region: ctx.region,
            containers: ctx.containers.clone(),
            layout: self.layout_of(node),
        }
    }

    /// The control a `<label>` names: its `for` target or first labelable
    /// descendant.
    fn label_control(&self, label: NodeId) -> Option<NodeId> {
        if let Some(target) = self.attr(label, "for") {
            return self
                .page
                .element_by_id(&target)
                .filter(|&node| LABELABLE.contains(&self.tag(node).as_str()));
        }
        self.descendants(label, LABELABLE.join(",").as_str())
            .into_iter()
            .find(|&node| {
                !(self.tag(node) == "input"
                    && self
                        .attr(node, "type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")))
            })
    }

    /// The `<label>` elements of a control.
    fn labels(&self, control: NodeId) -> Vec<NodeId> {
        let mut labels = Vec::new();
        if let Some(id) = self.attr(control, "id")
            && let Ok(found) = self.page.query_selector_all("label[for]")
        {
            labels.extend(
                found
                    .into_iter()
                    .filter(|&label| self.attr(label, "for").as_deref() == Some(id.as_str())),
            );
        }
        if let Some(ancestor) = self.closest_ancestor(control, &["label"])
            && !self.has_attr(ancestor, "for")
            && !labels.contains(&ancestor)
        {
            labels.push(ancestor);
        }
        labels
    }

    fn control_label(&mut self, node: NodeId, tag: &str, kind: &str) -> String {
        let candidates: [&dyn Fn(&mut Self) -> String; 8] = [
            &|walker| walker.attr(node, "aria-label").unwrap_or_default(),
            &|walker| walker.labelled_by(node),
            &|walker| {
                let labels = walker.labels(node);
                let text = labels
                    .into_iter()
                    .map(|label| walker.inner_text(label))
                    .collect::<Vec<_>>()
                    .join(" ");
                collapse(&text)
            },
            &|walker| {
                if tag == "input" && matches!(kind, "button" | "submit" | "reset") {
                    walker.attr(node, "value").unwrap_or_else(|| match kind {
                        "submit" => "Submit".to_string(),
                        "reset" => "Reset".to_string(),
                        _ => String::new(),
                    })
                } else {
                    String::new()
                }
            },
            &|walker| {
                if matches!(tag, "input" | "select" | "textarea") {
                    String::new()
                } else {
                    let text = collapse(&walker.inner_text(node));
                    if text.is_empty() {
                        walker.icon_name(node)
                    } else {
                        text
                    }
                }
            },
            &|walker| walker.attr(node, "title").unwrap_or_default(),
            &|walker| walker.attr(node, "placeholder").unwrap_or_default(),
            &|walker| walker.attr(node, "name").unwrap_or_default(),
        ];
        for candidate in candidates {
            let value = collapse(&candidate(self));
            if !value.is_empty() {
                return value;
            }
        }
        String::new()
    }

    fn control_block(&mut self, node: NodeId, ctx: &Ctx) -> Block {
        let tag = self.tag(node);
        let role = self.role(node);
        let kind_attr = self.attr(node, "type").map_or_else(
            || if tag == "button" { "submit" } else { "text" }.to_string(),
            |kind| kind.to_ascii_lowercase(),
        );
        let mut kind = ControlKind::Other;
        let mut value = String::new();
        let mut checked = None;
        let mut options = Vec::new();
        let aria_checked = || self.attr(node, "aria-checked").as_deref() == Some("true");
        if tag == "select" || role == "combobox" {
            kind = ControlKind::Select;
            if tag == "select" {
                (options, value) = self.select_state(node);
            } else {
                value = collapse(
                    &self
                        .attr(node, "value")
                        .unwrap_or_else(|| self.page.text_content(node)),
                );
            }
        } else if tag == "textarea" {
            kind = ControlKind::TextArea;
            value = self.page.text_content(node);
        } else if tag == "input" {
            kind = match kind_attr.as_str() {
                "button" | "submit" | "reset" | "image" => ControlKind::Button,
                "checkbox" => ControlKind::Checkbox,
                "radio" => ControlKind::Radio,
                "password" => ControlKind::Password,
                "range" | "color" | "file" => ControlKind::Other,
                _ => ControlKind::TextInput,
            };
            if matches!(kind, ControlKind::Checkbox | ControlKind::Radio) {
                checked = Some(self.has_attr(node, "checked"));
            }
            // Never extract what a password field holds.
            if kind == ControlKind::TextInput {
                value = self.attr(node, "value").unwrap_or_default();
            }
        } else if tag == "button" || role == "button" {
            kind = ControlKind::Button;
        } else if matches!(role.as_str(), "checkbox" | "switch" | "menuitemcheckbox") {
            kind = ControlKind::Checkbox;
            checked = Some(aria_checked());
        } else if matches!(role.as_str(), "radio" | "menuitemradio") {
            kind = ControlKind::Radio;
            checked = Some(aria_checked());
        } else if matches!(role.as_str(), "textbox" | "searchbox")
            || self.has_attr(node, "contenteditable")
        {
            kind = if self.attr(node, "aria-multiline").as_deref() == Some("true") {
                ControlKind::TextArea
            } else {
                ControlKind::TextInput
            };
            value = collapse(&self.inner_text(node));
        }
        let label = self.control_label(node, &tag, &kind_attr);
        let placeholder = collapse(
            &self
                .attr(node, "placeholder")
                .or_else(|| self.attr(node, "aria-placeholder"))
                .unwrap_or_default(),
        );
        let disabled = self.has_attr(node, "disabled")
            || self.attr(node, "aria-disabled").as_deref() == Some("true");
        Block {
            id: self.ids.block(node),
            kind: BlockKind::Control(Control {
                action_id: Some(self.ids.action(node, ActionTarget::Control(node))),
                kind,
                label,
                value,
                placeholder,
                checked,
                options,
                disabled,
            }),
            region: ctx.region,
            containers: ctx.containers.clone(),
            layout: self.layout_of(node),
        }
    }

    /// A `<select>`'s option labels and the label of its selected option.
    fn select_state(&self, node: NodeId) -> (Vec<String>, String) {
        let all = self.descendants(node, "option");
        let options = all
            .iter()
            .take(MAX_SELECT_OPTIONS)
            .map(|&option| self.option_text(option))
            .collect();
        let selected = all
            .iter()
            .copied()
            .rfind(|&option| self.has_attr(option, "selected"))
            .or_else(|| {
                (!self.has_attr(node, "multiple"))
                    .then(|| all.first().copied())
                    .flatten()
            });
        let value = selected.map_or_default(|option| self.option_text(option));
        (options, value)
    }

    fn option_text(&self, option: NodeId) -> String {
        let text = collapse(&self.page.text_content(option));
        if text.is_empty() {
            collapse(&self.attr(option, "label").unwrap_or_default())
        } else {
            text
        }
    }

    fn push_deferred(&mut self, deferred: Vec<Block>) {
        self.blocks.extend(deferred);
    }

    fn paragraph(&mut self, node: NodeId, ctx: &Ctx, extra_flags: u8) {
        let (runs, deferred) = self.inline_runs(node, ctx, extra_flags);
        if !runs.is_empty() {
            let id = self.ids.block(node);
            let layout = self.layout_of(node);
            self.emit(id, BlockKind::Paragraph { runs }, ctx, layout);
        }
        self.push_deferred(deferred);
    }

    fn heading(&mut self, node: NodeId, level: u8, ctx: &Ctx) {
        let (runs, deferred) = self.inline_runs(node, ctx, 0);
        if !runs.is_empty() {
            let id = self.ids.block(node);
            let layout = self.layout_of(node);
            self.emit(id, BlockKind::Heading { level, runs }, ctx, layout);
        }
        self.push_deferred(deferred);
    }

    /// Text directly inside a block container, between its block-level
    /// children, forms anonymous paragraphs.
    fn flow(&mut self, node: NodeId, ctx: &Ctx) {
        let pre = self.preformatted(node);
        let flags = self.style_flags(node, 0);
        let child_ctx = Ctx {
            depth: ctx.depth + 1,
            ..ctx.clone()
        };
        let mut acc: Option<(Acc, NodeId)> = None;
        let mut has_blocks = false;
        let children = self.page.children(node);
        // Whether any child is a block (then the parent's box is no good as
        // an anonymous paragraph's geometry).
        for &child in &children {
            if self.is_element(child) && !self.hidden(child) && self.is_block_level(child) {
                has_blocks = true;
                break;
            }
        }
        for child in children {
            match self.page.kind(child) {
                Some(NodeKind::Text) => {
                    let (current, _) = acc.get_or_insert_with(|| {
                        (
                            Acc {
                                pre,
                                ..Acc::default()
                            },
                            child,
                        )
                    });
                    self.collect_inline(child, flags, ctx.link.as_ref(), current, &child_ctx);
                }
                Some(NodeKind::Element) => {
                    if self.hidden(child) {
                        continue;
                    }
                    if self.is_block_level(child) {
                        if let Some((current, anchor)) = acc.take() {
                            self.flush(current, anchor, node, has_blocks, ctx);
                        }
                        self.block(child, &child_ctx);
                    } else {
                        let (current, _) = acc.get_or_insert_with(|| {
                            (
                                Acc {
                                    pre,
                                    ..Acc::default()
                                },
                                child,
                            )
                        });
                        self.collect_inline(child, flags, ctx.link.as_ref(), current, &child_ctx);
                    }
                }
                _ => {}
            }
        }
        if let Some((current, anchor)) = acc.take() {
            self.flush(current, anchor, node, has_blocks, ctx);
        }
    }

    fn flush(&mut self, acc: Acc, anchor: NodeId, parent: NodeId, has_blocks: bool, ctx: &Ctx) {
        let runs = finish_runs(acc.runs);
        if !runs.is_empty() {
            let layout = match (acc.first, acc.last) {
                _ if !has_blocks => self.layout_of(parent),
                (Some(first), Some(last)) if !acc.own_text => self.range_layout(first, last),
                _ => None,
            };
            // Keyed by the first child that contributed (a text node or an
            // element), so anonymous paragraphs of one parent stay distinct.
            let id = self.ids.block(anchor);
            self.emit(id, BlockKind::Paragraph { runs }, ctx, layout);
        }
        self.push_deferred(acc.deferred);
    }

    fn inline_row(&mut self, node: NodeId, ctx: &Ctx) {
        let mut acc = Acc::default();
        let items = self
            .element_children(node)
            .into_iter()
            .filter(|&child| !self.hidden(child))
            .collect::<Vec<_>>();
        let child_ctx = Ctx {
            depth: ctx.depth + 1,
            ..ctx.clone()
        };
        let count = items.len();
        for (index, child) in items.into_iter().enumerate() {
            let before = acc.runs.len();
            self.collect_inline(child, 0, None, &mut acc, &child_ctx);
            let added = acc.runs[before..]
                .iter()
                .any(|run| !run.text.trim().is_empty());
            if added && index + 1 < count {
                acc.runs.push(RawRun {
                    pre: true,
                    separator: true,
                    ..RawRun::text(" · ", 0, None)
                });
            }
        }
        // Drop a trailing separator left by empty final items.
        while acc.runs.last().is_some_and(|run| run.separator) {
            acc.runs.pop();
        }
        let runs = finish_runs(acc.runs);
        if !runs.is_empty() {
            let id = self.ids.block(node);
            let layout = self.layout_of(node);
            self.emit(id, BlockKind::Paragraph { runs }, ctx, layout);
        }
        self.push_deferred(acc.deferred);
    }

    fn list_marker(
        &mut self,
        list: NodeId,
        item: NodeId,
        position: (usize, usize),
        depth: usize,
    ) -> String {
        let (index, count) = position;
        let style = self.property(list, "list-style-type");
        // An engine that does not serialize `list-style-type` shows whether
        // the item has a marker by painting one.
        if style == "none" || (style.is_empty() && !self.marked.contains(&item)) {
            return String::new();
        }
        if self.tag(list) == "ol" {
            let reversed = self.has_attr(list, "reversed");
            let start = self
                .attr(list, "start")
                .and_then(|start| start.trim().parse::<i64>().ok())
                .unwrap_or_else(|| {
                    if reversed {
                        i64::try_from(count).unwrap_or(1)
                    } else {
                        1
                    }
                });
            let offset = i64::try_from(index).unwrap_or(0);
            let n = if reversed {
                start - offset
            } else {
                start + offset
            };
            let kind = self.attr(list, "type").unwrap_or_default();
            let letter = |base: u8| {
                let position = u8::try_from((n - 1).rem_euclid(26)).unwrap_or(0);
                format!("{}.", char::from(base + position))
            };
            if kind == "a" || matches!(style.as_str(), "lower-alpha" | "lower-latin") {
                return letter(b'a');
            }
            if kind == "A" || matches!(style.as_str(), "upper-alpha" | "upper-latin") {
                return letter(b'A');
            }
            return format!("{n}.");
        }
        ["•", "◦", "▪"][depth.min(2)].to_string()
    }

    fn list(&mut self, node: NodeId, ctx: &Ctx) {
        if self.is_inline_row(node) {
            self.inline_row(node, ctx);
            return;
        }
        let depth = ctx
            .containers
            .iter()
            .filter(|container| {
                matches!(container, Container::ListItem { marker, .. } if !marker.is_empty())
            })
            .count();
        let children = self.element_children(node);
        let items = children
            .iter()
            .copied()
            .filter(|&child| self.tag(child) == "li" && !self.hidden(child))
            .collect::<Vec<_>>();
        let count = items.len();
        for (index, li) in items.into_iter().enumerate() {
            let marker = self.list_marker(node, li, (index, count), depth);
            let item = self.ids.block(li);
            let item_ctx = ctx.with_container(Container::ListItem { item, marker });
            self.flow(li, &item_ctx);
        }
        // Non-item children (rare, invalid HTML) still render.
        for child in children {
            if self.tag(child) != "li" && !self.hidden(child) {
                self.block(child, ctx);
            }
        }
    }

    fn definition_list(&mut self, node: NodeId, ctx: &Ctx) {
        for child in self.element_children(node) {
            if self.hidden(child) {
                continue;
            }
            match self.tag(child).as_str() {
                "dt" => self.paragraph(child, ctx, TextStyle::STRONG.0),
                "dd" => self.flow(child, &ctx.with_container(Container::Indent)),
                "div" => self.definition_list(child, ctx),
                _ => self.block(child, ctx),
            }
        }
    }

    /// The table's rows in `HTMLTableElement.rows` order.
    fn table_rows(&self, table: NodeId) -> Vec<NodeId> {
        let children = self.element_children(table);
        let section = |name: &str| {
            children
                .iter()
                .filter(|&&child| self.tag(child) == name)
                .flat_map(|&child| self.element_children(child))
                .filter(|&row| self.tag(row) == "tr")
                .collect::<Vec<_>>()
        };
        let mut rows = section("thead");
        for &child in &children {
            match self.tag(child).as_str() {
                "tr" => rows.push(child),
                "tbody" => rows.extend(
                    self.element_children(child)
                        .into_iter()
                        .filter(|&row| self.tag(row) == "tr"),
                ),
                _ => {}
            }
        }
        rows.extend(section("tfoot"));
        rows
    }

    fn row_cells(&self, row: NodeId) -> Vec<NodeId> {
        self.element_children(row)
            .into_iter()
            .filter(|&cell| matches!(self.tag(cell).as_str(), "td" | "th"))
            .collect()
    }

    fn is_data_table(&mut self, table: NodeId) -> bool {
        let role = self.role(table);
        if matches!(role.as_str(), "presentation" | "none") {
            return false;
        }
        if !self.descendants(table, "table").is_empty() {
            return false;
        }
        let children = self.element_children(table);
        if children
            .iter()
            .any(|&child| matches!(self.tag(child).as_str(), "caption" | "thead"))
            || !self.descendants(table, "th").is_empty()
            || matches!(role.as_str(), "table" | "grid" | "treegrid")
        {
            return true;
        }
        let rows = self
            .table_rows(table)
            .into_iter()
            .filter(|&row| !self.hidden(row))
            .collect::<Vec<_>>();
        if rows.len() < 2 {
            return false;
        }
        let counts = rows
            .iter()
            .map(|&row| self.row_cells(row).len())
            .collect::<std::collections::BTreeSet<_>>();
        if counts.len() != 1 || self.row_cells(rows[0]).len() < 2 {
            return false;
        }
        for row in rows {
            for cell in self.row_cells(row) {
                if self.contains_block_level(cell) {
                    return false;
                }
            }
        }
        true
    }

    fn data_table(&mut self, node: NodeId, ctx: &Ctx) {
        let mut rows = Vec::new();
        // The controls in the cells, which hold text only: they are listed below the table.
        let mut controls = Vec::new();
        for row in self.table_rows(node).into_iter().take(MAX_TABLE_ROWS) {
            if self.hidden(row) {
                continue;
            }
            let in_head = self
                .page
                .parent(row)
                .is_some_and(|parent| self.tag(parent) == "thead");
            let mut cells = Vec::new();
            for cell in self.row_cells(row) {
                if self.hidden(cell) {
                    continue;
                }
                let (runs, deferred) = self.inline_runs(cell, ctx, 0);
                controls.extend(deferred);
                let text = trowser_render::runs_text(&runs);
                let colspan = self
                    .attr(cell, "colspan")
                    .and_then(|span| span.trim().parse::<u16>().ok())
                    .unwrap_or(1)
                    .clamp(1, 64);
                cells.push(TableCell {
                    header: self.tag(cell) == "th",
                    colspan,
                    numeric: !text.is_empty() && is_numeric(&text),
                    runs,
                });
            }
            if !cells.iter().any(|cell| !cell.runs.is_empty()) {
                continue;
            }
            let header = in_head || cells.iter().all(|cell| cell.header);
            rows.push(TableRow { header, cells });
        }
        controls.retain(|block| matches!(block.kind, BlockKind::Control(_)));
        if rows.is_empty() {
            self.push_deferred(controls);
            return;
        }
        let (caption, mut deferred) = self
            .element_children(node)
            .into_iter()
            .find(|&child| self.tag(child) == "caption")
            .map_or_default(|caption| self.inline_runs(caption, ctx, 0));
        deferred.retain(|block| matches!(block.kind, BlockKind::Control(_)));
        let id = self.ids.block(node);
        let layout = self.layout_of(node);
        self.emit(id, BlockKind::Table(Table { caption, rows }), ctx, layout);
        self.push_deferred(deferred);
        self.push_deferred(controls);
    }

    /// A table used for page layout: each row reads as one line of its
    /// cells' inline content, unless a cell holds block structure.
    fn layout_table(&mut self, node: NodeId, ctx: &Ctx) {
        let child_ctx = Ctx {
            depth: ctx.depth + 1,
            ..ctx.clone()
        };
        for row in self.table_rows(node) {
            if self.hidden(row) {
                continue;
            }
            let cells = self
                .row_cells(row)
                .into_iter()
                .filter(|&cell| !self.hidden(cell))
                .collect::<Vec<_>>();
            let mut structured = false;
            for &cell in &cells {
                if self.contains_block_level(cell) {
                    structured = true;
                    break;
                }
            }
            if structured {
                for cell in cells {
                    self.flow(cell, &child_ctx);
                }
                continue;
            }
            let mut acc = Acc::default();
            for cell in cells {
                self.collect_inline(cell, 0, None, &mut acc, &child_ctx);
                acc.runs.push(RawRun::text(" ", 0, None));
            }
            let runs = finish_runs(acc.runs);
            if !runs.is_empty() {
                let id = self.ids.block(row);
                let layout = self.layout_of(row);
                self.emit(id, BlockKind::Paragraph { runs }, ctx, layout);
            }
            self.push_deferred(acc.deferred);
        }
    }

    fn details(&mut self, node: NodeId, ctx: &Ctx) {
        let summary = self
            .element_children(node)
            .into_iter()
            .find(|&child| self.tag(child) == "summary");
        let open = self.has_attr(node, "open");
        if let Some(summary) = summary {
            let (mut runs, _) = self.inline_runs(summary, ctx, 0);
            if runs.is_empty() {
                runs.push(TextRun::plain("Details"));
            }
            let action = self
                .ids
                .action(summary, ActionTarget::Disclosure { details: node });
            let id = self.ids.block(summary);
            let layout = self.layout_of(summary);
            self.emit(
                id,
                BlockKind::Disclosure {
                    runs,
                    open,
                    action_id: Some(action),
                },
                ctx,
                layout,
            );
        }
        if !open {
            return;
        }
        let child_ctx = Ctx {
            depth: ctx.depth + 1,
            ..ctx.clone()
        };
        for child in self.page.children(node) {
            if Some(child) == summary {
                continue;
            }
            match self.page.kind(child) {
                Some(NodeKind::Element) if !self.hidden(child) => self.block(child, &child_ctx),
                Some(NodeKind::Text) => {
                    let text = collapse(&self.page.text_content(child));
                    if !text.is_empty() {
                        let id = self.ids.block(child);
                        self.emit(id, BlockKind::paragraph(text), ctx, None);
                    }
                }
                _ => {}
            }
        }
    }

    fn preformatted_block(&mut self, node: NodeId, ctx: &Ctx) {
        let language = self.descendants(node, "code").first().and_then(|&code| {
            self.attr(code, "class").and_then(|classes| {
                classes.split_whitespace().find_map(|name| {
                    name.strip_prefix("language-")
                        .or_else(|| name.strip_prefix("lang-"))
                        .map(str::to_string)
                })
            })
        });
        let mut text = String::new();
        self.pre_text(node, &mut text, 0);
        let text = limit_blank_lines(text.trim_end());
        if !text.is_empty() {
            let id = self.ids.block(node);
            let layout = self.layout_of(node);
            self.emit(id, BlockKind::Code { text, language }, ctx, layout);
        }
    }

    fn pre_text(&mut self, node: NodeId, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in self.page.children(node) {
            match self.page.kind(child) {
                Some(NodeKind::Text) => out.push_str(&self.page.text_content(child)),
                Some(NodeKind::Element) if !self.hidden(child) => {
                    if self.tag(child) == "br" {
                        out.push('\n');
                    } else {
                        self.pre_text(child, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn block(&mut self, node: NodeId, parent: &Ctx) {
        if parent.depth > MAX_DEPTH || self.hidden(node) {
            return;
        }
        let mut ctx = Ctx {
            region: self.region_of(node, parent.region),
            depth: parent.depth + 1,
            ..parent.clone()
        };
        let tag = self.tag(node);
        // A link displayed as a block (a card) links everything inside it.
        if tag == "a"
            && let Some(href) = self.attr(node, "href")
        {
            ctx.link = Some(self.link_for(node, &href));
        }
        if let Some(level) = heading_level(&tag) {
            self.heading(node, level, &ctx);
            return;
        }
        if self.role(node) == "heading" {
            let level = self
                .attr(node, "aria-level")
                .and_then(|level| level.trim().parse::<u8>().ok())
                .filter(|&level| level > 0)
                .unwrap_or(2);
            self.heading(node, level, &ctx);
            return;
        }
        if self.is_control(node) {
            let block = self.control_block(node, &ctx);
            self.blocks.push(block);
            return;
        }
        match tag.as_str() {
            "p" => return self.paragraph(node, &ctx, 0),
            "pre" => return self.preformatted_block(node, &ctx),
            "table" => {
                if self.is_data_table(node) {
                    self.data_table(node, &ctx);
                } else {
                    self.layout_table(node, &ctx);
                }
                return;
            }
            "ul" | "ol" | "menu" => return self.list(node, &ctx),
            "dl" => return self.definition_list(node, &ctx),
            "blockquote" => return self.flow(node, &ctx.with_container(Container::Quote)),
            "details" => return self.details(node, &ctx),
            "hr" => {
                let id = self.ids.block(node);
                let layout = self.layout_of(node);
                return self.emit(id, BlockKind::Rule, &ctx, layout);
            }
            "img" => {
                let block = self.image_block(node, &ctx, ctx.link.as_ref());
                self.blocks.push(block);
                return;
            }
            "picture" => {
                if let Some(img) = self.descendants(node, "img").first().copied() {
                    let block = self.image_block(img, &ctx, ctx.link.as_ref());
                    self.blocks.push(block);
                }
                return;
            }
            "figcaption" => return self.paragraph(node, &ctx, TextStyle::EMPHASIS.0),
            "svg" => return,
            _ => {}
        }
        if MEDIA.contains(&tag.as_str()) {
            let block = self.media_block(node, &ctx);
            self.blocks.push(block);
            return;
        }
        if self.is_inline_row(node) {
            self.inline_row(node, &ctx);
            return;
        }
        self.flow(node, &ctx);
    }
}

fn media_kind(tag: &str) -> MediaKind {
    match tag {
        "video" => MediaKind::Video,
        "audio" => MediaKind::Audio,
        "canvas" => MediaKind::Canvas,
        "iframe" => MediaKind::Iframe,
        "embed" => MediaKind::Embed,
        "object" => MediaKind::Object,
        _ => MediaKind::Unknown,
    }
}

/// The smallest rectangle holding both.
fn union(a: CellRect, b: CellRect) -> CellRect {
    let (col, row) = (a.col.min(b.col), a.row.min(b.row));
    CellRect::new(
        col,
        row,
        a.right().max(b.right()) - col,
        a.bottom().max(b.bottom()) - row,
    )
}

fn heading_level(tag: &str) -> Option<u8> {
    let digit = tag.strip_prefix('h')?;
    let level = digit.parse::<u8>().ok()?;
    (1..=6).contains(&level).then_some(level)
}

/// Whether a `clip` leaves nothing of an element.
fn is_clipped(clip: &str) -> bool {
    let Some(edges) = clip.strip_prefix("rect(") else {
        return false;
    };
    let edges: Vec<_> = edges
        .trim_end_matches(')')
        .split([',', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| parse_px(part).unwrap_or_else(|| f64::from(u8::from(part != "0"))))
        .collect();
    edges.len() == 4 && edges.iter().all(|&edge| edge == 0.0)
}

/// Number of tracks in a computed `grid-template-columns` value. A
/// `repeat()` counts its repetitions (auto-fill and auto-fit count as two).
fn grid_tracks(value: &str) -> usize {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut depth = 0_usize;
    let mut in_names = false;
    for ch in value.chars() {
        match ch {
            '[' if depth == 0 => in_names = true,
            ']' if depth == 0 => in_names = false,
            _ if in_names => {}
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
        .iter()
        .map(|token| {
            token.strip_prefix("repeat(").map_or(1, |rest| {
                let count = rest.split(',').next().unwrap_or_default().trim();
                count
                    .parse::<usize>()
                    .unwrap_or_else(|_| if count.starts_with("auto") { 2 } else { 1 })
            })
        })
        .sum()
}

fn num_u32(value: f64) -> Option<u32> {
    let rounded = value.round();
    if rounded.is_finite() && rounded >= 0.0 && rounded <= f64::from(u32::MAX) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "range checked above"
        )]
        Some(rounded as u32)
    } else {
        None
    }
}

/// Whether a cell's text looks numeric (right-aligned in tables).
fn is_numeric(text: &str) -> bool {
    let trimmed = text.trim_end();
    let body = trimmed.trim_start_matches(|ch: char| ch.is_whitespace() || "$€£¥%+-−".contains(ch));
    let mut chars = body.chars().peekable();
    if !chars.peek().is_some_and(char::is_ascii_digit) {
        return false;
    }
    let rest = body.trim_start_matches(|ch: char| {
        ch.is_ascii_digit() || ".,".contains(ch) || ch.is_whitespace()
    });
    rest.is_empty() || (rest.chars().count() == 1 && "%kKmMbB".contains(rest))
}

fn limit_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0;
    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines > 3 {
                continue;
            }
        } else {
            newlines = 0;
        }
        out.push(ch);
    }
    out
}

const fn is_collapsible_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if is_collapsible_space(ch) {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(ch);
            space = false;
        }
    }
    out
}

/// Normalize raw runs into the model: collapse whitespace across run
/// boundaries, trim the paragraph edges, merge equal neighbours.
fn finish_runs(raw: Vec<RawRun>) -> Vec<TextRun> {
    let mut out: Vec<TextRun> = Vec::new();
    let mut pending_space = false;
    let mut started = false;
    for run in raw {
        let mut text = if run.pre {
            run.text.clone()
        } else {
            collapse_spaces(&run.text)
        };
        if run.hard {
            pending_space = false;
            if !started {
                continue;
            }
            text = "\n".to_string();
        } else if !run.pre {
            if let Some(rest) = text.strip_prefix(' ') {
                pending_space = started;
                text = rest.to_string();
            }
            if text.is_empty() {
                continue;
            }
            if pending_space {
                // A space between two runs belongs to the side that is not a
                // link, so links never start or end with one.
                match out.last_mut() {
                    Some(previous) if previous.link.is_none() => previous.text.push(' '),
                    Some(_) if run.link.is_some() => out.push(TextRun::plain(" ")),
                    _ => text.insert(0, ' '),
                }
            }
            pending_space = text.ends_with(' ');
            if pending_space {
                text.pop();
            }
        }
        if text.is_empty() {
            continue;
        }
        started = true;
        let style = TextStyle(run.style);
        match out.last_mut() {
            Some(last) if last.style == style && last.link == run.link => last.text.push_str(&text),
            _ => out.push(TextRun {
                text,
                style,
                link: run.link,
            }),
        }
    }
    // A line break at the end shows nothing.
    while let Some(last) = out.last_mut()
        && last.text.ends_with('\n')
    {
        let trimmed = last.text.trim_end_matches('\n').len();
        last.text.truncate(trimmed);
        if last.text.is_empty() {
            out.pop();
        }
    }
    out.retain(|run| !run.text.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use trowser_render::{Link, TextStyle};

    use super::{RawRun, finish_runs, grid_tracks, is_numeric, limit_blank_lines};

    fn link(url: &str) -> Link {
        Link {
            url: url.to_string(),
            action_id: None,
        }
    }

    #[test]
    fn runs_collapse_whitespace_across_boundaries() {
        let runs = finish_runs(vec![
            RawRun::text("  Hello\n  ", 0, None),
            RawRun::text(" world ", TextStyle::STRONG.0, None),
            RawRun::text("!", 0, None),
        ]);
        let texts = runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>();
        assert_eq!(texts, ["Hello ", "world ", "!"]);
    }

    #[test]
    fn links_never_start_or_end_with_a_space() {
        let runs = finish_runs(vec![
            RawRun::text("see ", 0, None),
            RawRun::text(" the link ", 0, Some(link("https://e/"))),
            RawRun::text(" now", 0, None),
        ]);
        let texts = runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>();
        assert_eq!(texts, ["see ", "the link", " now"]);
    }

    #[test]
    fn hard_breaks_are_kept_inside_and_dropped_at_the_end() {
        let hard = RawRun {
            hard: true,
            ..RawRun::text("\n", 0, None)
        };
        let runs = finish_runs(vec![
            hard.clone(),
            RawRun::text("a", 0, None),
            hard.clone(),
            RawRun::text("b", 0, None),
            hard,
        ]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "a\nb");
    }

    #[test]
    fn preformatted_runs_keep_spaces() {
        let runs = finish_runs(vec![RawRun {
            pre: true,
            ..RawRun::text("a   b", 0, None)
        }]);
        assert_eq!(runs[0].text, "a   b");
    }

    #[test]
    fn numeric_cells() {
        assert!(is_numeric("1,536"));
        assert!(is_numeric("$ 12.5k"));
        assert!(is_numeric("45%"));
        assert!(!is_numeric("Label"));
        assert!(!is_numeric("12 apples"));
    }

    #[test]
    fn grid_track_counts() {
        assert_eq!(grid_tracks("1fr 1fr"), 2);
        assert_eq!(grid_tracks("200px 1fr"), 2);
        assert_eq!(grid_tracks("repeat(3, 1fr)"), 3);
        assert_eq!(grid_tracks("repeat(auto-fill, minmax(10px, 1fr))"), 2);
        assert_eq!(grid_tracks("[a] minmax(0px, 1fr) [b] 2fr"), 2);
        assert_eq!(grid_tracks("1fr"), 1);
    }

    #[test]
    fn blank_lines_are_limited() {
        assert_eq!(limit_blank_lines("a\n\n\n\n\nb"), "a\n\n\nb");
    }
}
