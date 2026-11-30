//! The items a page shows in one render mode.
//!
//! A [`Document`] is the keyed, ordered list of things the terminal shows for
//! a page: its blocks (filtered by mode) and, in page mode, one collapsed
//! summary for each run of page chrome (navigation, header, footer, aside)
//! the user has not expanded. It also numbers links and controls the way
//! [`SemanticPage::links`] does, so hit ids match `follow <id>`.

use std::collections::{BTreeMap, BTreeSet};

use trowser_render::{
    Block, BlockId, BlockKind, BlockLayout, Container, PageControl, PageLink, SemanticPage,
    SemanticRegion,
};

use crate::RenderMode;

/// Largest vertical gap between two blocks, in CSS pixels, that is shown
/// without a blank row: smaller than a paragraph margin (about 1em).
const MAX_TIGHT_GAP_PX: f64 = 4.0;

/// Identity of one shown item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemKey {
    /// A page block.
    Block(BlockId),
    /// A collapsed run of page chrome, keyed by its first block.
    Region(BlockId),
}

impl std::fmt::Display for ItemKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Block(id) => write!(f, "b{}", id.0),
            Self::Region(id) => write!(f, "r{}", id.0),
        }
    }
}

/// What an item shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    /// The page block at this index of [`SemanticPage::blocks`].
    Block(usize),
    /// A collapsed run of chrome blocks.
    Region {
        /// Region of the run.
        region: SemanticRegion,
        /// Indices of its blocks in [`SemanticPage::blocks`].
        blocks: std::ops::Range<usize>,
        /// Links inside the run.
        links: usize,
    },
}

/// One shown item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Stable identity across re-extractions of the same document.
    pub key: ItemKey,
    /// What the item shows.
    pub kind: ItemKind,
    /// Blank rows above the item.
    pub margin_top: u16,
    /// For each container of the block, whether this item opens it (shows
    /// the list marker); later blocks of the same list item align under it.
    pub opens: Vec<bool>,
    /// Sticky section level when the item is a heading.
    pub section_level: Option<u16>,
    /// Index of the innermost enclosing heading item.
    pub section_parent: Option<usize>,
}

/// The items of a page in one render mode.
#[derive(Debug, Clone, Default)]
pub struct Document {
    items: Vec<Item>,
    index_of: BTreeMap<ItemKey, usize>,
    links: Vec<PageLink>,
    link_ids: BTreeMap<(BlockId, Option<usize>), u32>,
    controls: BTreeMap<BlockId, PageControl>,
}

impl Document {
    /// Build the items `page` shows in `mode`, with the chrome runs keyed in
    /// `expanded` shown in full.
    #[must_use]
    pub fn new(page: &SemanticPage, mode: RenderMode, expanded: &BTreeSet<BlockId>) -> Self {
        let (links, occurrences) = page.link_occurrences();
        let link_ids = occurrences.into_iter().collect();
        let controls = page
            .controls()
            .into_iter()
            .map(|control| (control.block, control))
            .collect();
        let mut builder = Builder::default();
        let reader_main = mode == RenderMode::Reader && page.has_main_region();
        let mut index = 0;
        while index < page.blocks.len() {
            let block = &page.blocks[index];
            if mode == RenderMode::Reader {
                // Reader mode shows the main content, or, on pages without
                // landmarks, everything that is not chrome.
                let keep = if reader_main {
                    block.region == SemanticRegion::Main
                } else {
                    !block.region.is_chrome()
                };
                if keep {
                    builder.push_block(page, index);
                }
                index += 1;
                continue;
            }
            if block.region.is_chrome() && !expanded.contains(&block.id) {
                let end = page.blocks[index..]
                    .iter()
                    .position(|next| next.region != block.region)
                    .map_or(page.blocks.len(), |offset| index + offset);
                let link_count = links
                    .iter()
                    .filter(|link| {
                        page.blocks[index..end]
                            .iter()
                            .any(|block| block.id == link.block)
                    })
                    .count();
                builder.push_region(block.id, block.region, index..end, link_count);
                index = end;
                continue;
            }
            builder.push_block(page, index);
            index += 1;
        }
        let index_of = builder
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.key, index))
            .collect();
        Self {
            items: builder.items,
            index_of,
            links,
            link_ids,
            controls,
        }
    }

    /// The items in order.
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Index of the item with `key`.
    #[must_use]
    pub fn index_of(&self, key: ItemKey) -> Option<usize> {
        self.index_of.get(&key).copied()
    }

    /// Every link of the page, numbered.
    #[must_use]
    pub fn links(&self) -> &[PageLink] {
        &self.links
    }

    /// The number of the link in `block` at inline run `run_index`.
    #[must_use]
    pub fn link_id(&self, block: BlockId, run_index: Option<usize>) -> Option<u32> {
        self.link_ids.get(&(block, run_index)).copied()
    }

    /// The link numbered `id`.
    #[must_use]
    pub fn link(&self, id: u32) -> Option<&PageLink> {
        id.checked_sub(1)
            .and_then(|index| self.links.get(usize::try_from(index).ok()?))
    }

    /// The numbered control a block holds.
    #[must_use]
    pub fn control(&self, block: BlockId) -> Option<&PageControl> {
        self.controls.get(&block)
    }

    /// The control numbered `id`.
    #[must_use]
    pub fn control_by_id(&self, id: u32) -> Option<&PageControl> {
        self.controls.values().find(|control| control.id == id)
    }
}

#[derive(Default)]
struct Builder {
    items: Vec<Item>,
    /// Item indices of the open headings, outermost first, with their levels.
    headings: Vec<(u8, usize)>,
    /// Containers of the previous block item.
    previous: Option<Vec<Container>>,
    /// Browser geometry of the previous block item.
    previous_layout: Option<BlockLayout>,
}

impl Builder {
    fn push_block(&mut self, page: &SemanticPage, index: usize) {
        let block = &page.blocks[index];
        let opens = self.opens(block);
        let margin_top = self.margin(block);
        let (section_level, section_parent) = match &block.kind {
            BlockKind::Heading { level, .. } => {
                while self
                    .headings
                    .last()
                    .is_some_and(|(open, _)| *open >= *level)
                {
                    self.headings.pop();
                }
                let parent = self.headings.last().map(|(_, item)| *item);
                self.headings.push((*level, self.items.len()));
                (Some(u16::from(level.saturating_sub(1))), parent)
            }
            _ => (None, self.headings.last().map(|(_, item)| *item)),
        };
        self.items.push(Item {
            key: ItemKey::Block(block.id),
            kind: ItemKind::Block(index),
            margin_top,
            opens,
            section_level,
            section_parent,
        });
        self.previous = Some(block.containers.clone());
        self.previous_layout = block.layout;
    }

    fn push_region(
        &mut self,
        first: BlockId,
        region: SemanticRegion,
        blocks: std::ops::Range<usize>,
        links: usize,
    ) {
        let margin_top = u16::from(!self.items.is_empty());
        self.items.push(Item {
            key: ItemKey::Region(first),
            kind: ItemKind::Region {
                region,
                blocks,
                links,
            },
            margin_top,
            opens: Vec::new(),
            section_level: None,
            section_parent: self.headings.last().map(|(_, item)| *item),
        });
        self.previous = None;
        self.previous_layout = None;
    }

    /// Which containers this block opens: a list item opens at its first block.
    fn opens(&self, block: &Block) -> Vec<bool> {
        let previous = self.previous.as_deref().unwrap_or_default();
        let mut shared = true;
        block
            .containers
            .iter()
            .enumerate()
            .map(|(depth, container)| {
                shared = shared && previous.get(depth) == Some(container);
                !shared
            })
            .collect()
    }

    /// Blank rows above a block. Headings always get one. Otherwise the
    /// browser's own spacing decides when both blocks have geometry: no
    /// blank row where the page shows no vertical gap (rows of a layout
    /// table, a label beside its field, list items), one where it does.
    /// Without geometry, items of one list are tight and everything else
    /// is separated.
    fn margin(&self, block: &Block) -> u16 {
        let Some(previous) = self.previous.as_deref() else {
            return u16::from(!self.items.is_empty());
        };
        if matches!(block.kind, BlockKind::Heading { .. }) {
            return 1;
        }
        if let (Some(above), Some(here)) = (self.previous_layout, block.layout)
            && above.is_non_empty()
            && here.is_non_empty()
        {
            let gap = here.y - (above.y + above.height);
            return u16::from(!(-2.0..MAX_TIGHT_GAP_PX).contains(&gap));
        }
        let in_list = |containers: &[Container]| {
            containers
                .iter()
                .rposition(|container| matches!(container, Container::ListItem { .. }))
        };
        let tight = matches!(block.kind, BlockKind::Paragraph { .. })
            && match (in_list(&block.containers), in_list(previous)) {
                // Siblings in one list, or a nested list continuing an item.
                (Some(depth), Some(previous_depth)) => {
                    block.containers[..depth] == previous[..depth.min(previous.len())]
                        || depth > previous_depth
                }
                _ => false,
            };
        u16::from(!tight)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use trowser_render::{
        Block, BlockId, BlockKind, Container, SemanticPage, SemanticRegion, TextRun,
    };

    use super::{Document, ItemKey, ItemKind};
    use crate::RenderMode;

    fn block(id: u32, region: SemanticRegion) -> Block {
        Block::new(BlockId(id), BlockKind::paragraph(format!("block {id}"))).in_region(region)
    }

    fn page(blocks: Vec<Block>) -> SemanticPage {
        SemanticPage {
            blocks,
            ..SemanticPage::default()
        }
    }

    #[test]
    fn reader_mode_shows_main_content_only_when_the_page_marks_it() {
        let marked = page(vec![
            block(1, SemanticRegion::Navigation),
            block(2, SemanticRegion::Main),
            block(3, SemanticRegion::Footer),
        ]);
        let document = Document::new(&marked, RenderMode::Reader, &BTreeSet::new());
        assert_eq!(
            document
                .items()
                .iter()
                .map(|item| item.key)
                .collect::<Vec<_>>(),
            [ItemKey::Block(BlockId(2))]
        );

        let unmarked = page(vec![
            block(1, SemanticRegion::Navigation),
            block(2, SemanticRegion::Unknown),
        ]);
        let document = Document::new(&unmarked, RenderMode::Reader, &BTreeSet::new());
        assert_eq!(document.items().len(), 1, "chrome is still left out");
    }

    #[test]
    fn page_mode_collapses_chrome_runs_until_expanded() {
        let page = page(vec![
            Block::new(
                BlockId(1),
                BlockKind::Paragraph {
                    runs: vec![TextRun::link("Home", "/"), TextRun::link("About", "/a")],
                },
            )
            .in_region(SemanticRegion::Navigation),
            block(2, SemanticRegion::Navigation),
            block(3, SemanticRegion::Main),
        ]);
        let document = Document::new(&page, RenderMode::Page, &BTreeSet::new());
        assert_eq!(document.items().len(), 2);
        assert_eq!(
            document.items()[0].kind,
            ItemKind::Region {
                region: SemanticRegion::Navigation,
                blocks: 0..2,
                links: 2,
            }
        );
        let expanded = BTreeSet::from([BlockId(1)]);
        let document = Document::new(&page, RenderMode::Page, &expanded);
        assert_eq!(document.items().len(), 3);
    }

    #[test]
    fn list_items_are_tight_and_open_their_marker_once() {
        let item = |id: u32, item: u32| {
            block(id, SemanticRegion::Main).in_containers(vec![Container::ListItem {
                item: BlockId(item),
                marker: "•".to_string(),
            }])
        };
        let page = page(vec![
            block(1, SemanticRegion::Main),
            item(2, 10),
            item(3, 10),
            item(4, 11),
        ]);
        let document = Document::new(&page, RenderMode::Page, &BTreeSet::new());
        let items = document.items();
        assert_eq!(
            items.iter().map(|item| item.margin_top).collect::<Vec<_>>(),
            [0, 1, 0, 0]
        );
        assert_eq!(items[1].opens, [true]);
        assert_eq!(items[2].opens, [false], "second block of the same item");
        assert_eq!(items[3].opens, [true]);
    }

    #[test]
    fn browser_gaps_decide_blank_rows() {
        let at = |id: u32, y: f64, height: f64| {
            let mut block = block(id, SemanticRegion::Main);
            block.layout = Some(trowser_render::BlockLayout {
                x: 0.0,
                y,
                width: 100.0,
                height,
            });
            block
        };
        let page = page(vec![at(1, 0.0, 20.0), at(2, 20.0, 20.0), at(3, 56.0, 20.0)]);
        let document = Document::new(&page, RenderMode::Page, &BTreeSet::new());
        assert_eq!(
            document
                .items()
                .iter()
                .map(|item| item.margin_top)
                .collect::<Vec<_>>(),
            [0, 0, 1]
        );
    }

    #[test]
    fn headings_form_nested_sections() {
        let heading = |id: u32, level: u8| Block::new(BlockId(id), BlockKind::heading(level, "h"));
        let page = page(vec![
            heading(1, 1),
            block(2, SemanticRegion::Unknown),
            heading(3, 2),
            block(4, SemanticRegion::Unknown),
            heading(5, 2),
        ]);
        let document = Document::new(&page, RenderMode::Page, &BTreeSet::new());
        let items = document.items();
        assert_eq!(items[0].section_level, Some(0));
        assert_eq!(items[2].section_level, Some(1));
        assert_eq!(items[2].section_parent, Some(0));
        assert_eq!(items[3].section_parent, Some(2));
        assert_eq!(
            items[4].section_parent,
            Some(0),
            "a sibling closes the previous"
        );
    }
}
