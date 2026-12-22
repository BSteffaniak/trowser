//! Visual page mode: the native engine's cell layout sent to the client.
//!
//! The daemon owns each native tab's document; the client paints its
//! [`LayoutSnapshot`] with `bmux_html_view`. Snapshots travel as
//! [`VisualFrame`]s: the document-wide parts ([`VisualHeader`]) plus one
//! [`BandUpdate`] per row band. A frame built against a base frame the client
//! still holds keeps every band whose rows and paint signature are unchanged
//! ([`BandUpdate::Keep`]) and only carries the items of the bands that paint
//! differently, so a keystroke in a form field sends one band, not the page.
//! A band whose items are those of the base frame moved by whole rows (content
//! above it grew or shrank) is sent as that move ([`BandUpdate::Shift`]): the
//! client rebuilds it from the base frame and shifts the terminal lines it
//! already shows instead of drawing them again. A band that changed only in
//! part (a scroll pane of the page moved, a line changed) is sent as a
//! [`BandUpdate::Patch`]: runs of the base band's items, as they were or slid
//! by the rows a pane scrolled, and the new items. The header's lists are
//! patched the same way against the base frame's ([`HeaderPatch`]).
//!
//! The layout types are `bmux_html_models`' engine-neutral snapshot models
//! (re-exported as [`layout`]); they carry no engine or protocol state.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

pub use bmux_html_models as layout;
use bmux_html_models::{
    Anchor, Band, CellRect, Focusable, HtmlError, IslandId, LayoutBox, LayoutSnapshot, LinkRegion,
    NodeId, RasterImage, RasterIsland, Rule, ScrollContainer, ScrollRequest, TextRun, Viewport,
};
use serde::{Deserialize, Serialize};
use trowser_session_models::TabId;

/// The document-wide parts of a layout snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualHeader {
    /// The viewport the document was laid out for.
    pub viewport: Option<Viewport>,
    /// Document width in columns.
    pub cols: u32,
    /// Document height in rows.
    pub rows: u32,
    /// The document title.
    pub title: Option<String>,
    /// Links and the cells they cover.
    pub links: Vec<LinkRegion>,
    /// Focus targets in tab order.
    pub focusables: Vec<Focusable>,
    /// Fragment targets.
    pub anchors: Vec<Anchor>,
    /// Set when the snapshot stands in for a failed layout.
    pub error: Option<HtmlError>,
    /// Whether the document's source is still arriving.
    pub streaming: bool,
    /// Elements the document scrolls itself (the page's own scroll panes).
    pub scroll_containers: Vec<ScrollContainer>,
    /// The lists sent as patches of the base frame's (left empty above).
    pub patch: HeaderPatch,
    /// The document rows whose root content the frame lists (around the view the
    /// request gave), or `None` for every row.
    pub root_rows: Option<Range<u32>>,
    /// Whether the document's layout goes on below what the frame lists.
    pub pending: bool,
}

/// The header lists of a delta frame sent as patches of the base frame's:
/// runs of its items (by element), as they were or moved by the rows a scroll
/// pane moved them, and new items.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HeaderPatch {
    /// [`VisualHeader::links`].
    pub links: Option<Vec<ItemRun<LinkRegion>>>,
    /// [`VisualHeader::focusables`].
    pub focusables: Option<Vec<ItemRun<Focusable>>>,
    /// [`VisualHeader::anchors`].
    pub anchors: Option<Vec<ItemRun<Anchor>>>,
    /// Whether [`VisualHeader::scroll_containers`] are the base frame's.
    pub scroll_containers_kept: bool,
}

/// Where a run of a patched band's items comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemRun<T> {
    /// `count` items of the base band from position `from`, as they were.
    Base {
        /// The first item's position in the base band's list.
        from: u32,
        /// How many.
        count: u32,
    },
    /// `count` items of the base band from position `from`, slid `by` rows
    /// (down when positive) and clipped to `clip` (a scroll pane moved its
    /// content, and the clips inside it with it).
    Slid {
        /// The first item's position in the base band's list.
        from: u32,
        /// How many.
        count: u32,
        /// How far they moved.
        by: i32,
        /// Their clip now.
        clip: Option<CellRect>,
    },
    /// Items the base band does not have.
    New(Vec<T>),
}

/// A band built from a band of the base frame and what changed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BandPatch {
    /// The band's rows.
    pub rows: Range<u32>,
    /// The band's paint signature.
    pub signature: u64,
    /// The base frame's band the runs refer to.
    pub base: u32,
    /// Element boxes, in paint order.
    pub boxes: Vec<ItemRun<LayoutBox>>,
    /// Rules.
    pub rules: Vec<ItemRun<Rule>>,
    /// Text runs.
    pub runs: Vec<ItemRun<TextRun>>,
    /// Raster islands.
    pub islands: Vec<ItemRun<RasterIsland>>,
}

/// The items painted in one row band.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BandContent {
    /// The rows the band covers.
    pub rows: Range<u32>,
    /// The band's paint signature (see `Band::signature`).
    pub signature: u64,
    /// Element boxes touching the band, in paint order.
    pub boxes: Vec<LayoutBox>,
    /// Rules touching the band.
    pub rules: Vec<Rule>,
    /// Text runs in the band.
    pub runs: Vec<TextRun>,
    /// Raster islands touching the band.
    pub islands: Vec<RasterIsland>,
}

/// One band of a frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BandUpdate {
    /// The band at this index of the base frame, unchanged.
    Keep(u32),
    /// The band's items.
    Paint(BandContent),
    /// The base frame's items on rows `rows - by`, moved `by` rows down (up when
    /// negative) onto the band's rows.
    Shift {
        /// The band's rows.
        rows: Range<u32>,
        /// How far the items moved.
        by: i32,
        /// The band's paint signature.
        signature: u64,
    },
    /// The band built from a band of the base frame (see [`BandPatch`]).
    Patch(BandPatch),
}

/// A layout snapshot, whole or relative to a base frame.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualFrame {
    /// The daemon's id for this frame; send it back as the base of the next
    /// request to receive a delta.
    pub generation: u64,
    /// The frame [`BandUpdate::Keep`] refers to; `None` for a whole frame.
    pub base: Option<u64>,
    /// Document-wide parts.
    pub header: VisualHeader,
    /// Every band of the snapshot, in order.
    pub bands: Vec<BandUpdate>,
}

/// Why a frame cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualFrameError {
    /// The frame is a delta and no base snapshot was given, or the given base
    /// is not the frame it was built against.
    MissingBase,
    /// A kept band does not exist in the base snapshot.
    UnknownBand(u32),
    /// A shifted band moves base items out of the document.
    BadShift,
    /// A patched band refers to base items that do not exist.
    BadPatch,
}

impl std::fmt::Display for VisualFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBase => f.write_str("visual frame delta without its base frame"),
            Self::UnknownBand(index) => write!(f, "visual frame keeps unknown band {index}"),
            Self::BadShift => f.write_str("visual frame shifts items out of the document"),
            Self::BadPatch => f.write_str("visual frame patches a band from missing items"),
        }
    }
}

impl std::error::Error for VisualFrameError {}

fn band_content(snapshot: &LayoutSnapshot, band: &Band) -> BandContent {
    fn pick<T: Clone>(items: &[T], indexes: &[u32]) -> Vec<T> {
        indexes
            .iter()
            .filter_map(|&index| items.get(index as usize).cloned())
            .collect()
    }
    BandContent {
        rows: band.rows.clone(),
        signature: band.signature,
        boxes: pick(&snapshot.boxes, &band.boxes),
        rules: pick(&snapshot.rules, &band.rules),
        runs: pick(&snapshot.runs, &band.runs),
        islands: pick(&snapshot.islands, &band.islands),
    }
}

/// Whether `next` starts where `range` ends.
const fn adjoins(range: &Range<u32>, next: &Range<u32>) -> bool {
    next.start == range.end
}

/// The rows an item covers.
trait Rows {
    fn rows(&self) -> Range<u32>;
    /// The item moved `by` rows (`None` when it would leave the document).
    fn moved(&self, by: i32) -> Option<Self>
    where
        Self: Sized;
    /// The item moved `by` rows with the clip `clip` (a scroll pane moved its
    /// content; `None` when it would leave the document).
    fn slid(&self, by: i32, clip: Option<CellRect>) -> Option<Self>
    where
        Self: Sized;
    /// The item's clip.
    fn clip(&self) -> Option<CellRect>;
    /// What tells the item apart from others wherever it moves: its element
    /// (or its shape) and its column.
    fn key(&self) -> (u64, u32);
}

const fn move_row(row: u32, by: i32) -> Option<u32> {
    row.checked_add_signed(by)
}

fn move_rect(rect: CellRect, by: i32) -> Option<CellRect> {
    Some(CellRect {
        row: move_row(rect.row, by)?,
        ..rect
    })
}

/// A clip moved `by` rows; `Err` when it would leave the document.
fn move_clip(clip: Option<CellRect>, by: i32) -> Result<Option<CellRect>, ()> {
    clip.map_or(Ok(None), |clip| move_rect(clip, by).map(Some).ok_or(()))
}

impl Rows for LayoutBox {
    fn rows(&self) -> Range<u32> {
        self.rect.rows()
    }

    fn moved(&self, by: i32) -> Option<Self> {
        Some(Self {
            rect: move_rect(self.rect, by)?,
            clip: move_clip(self.clip, by).ok()?,
            ..self.clone()
        })
    }

    fn slid(&self, by: i32, clip: Option<CellRect>) -> Option<Self> {
        Some(Self {
            rect: move_rect(self.rect, by)?,
            clip,
            ..self.clone()
        })
    }

    fn clip(&self) -> Option<CellRect> {
        self.clip
    }
    fn key(&self) -> (u64, u32) {
        (self.node.0, self.rect.col)
    }
}

impl Rows for Rule {
    fn rows(&self) -> Range<u32> {
        match self.axis {
            bmux_html_models::RuleAxis::Horizontal => self.start.row..self.start.row + 1,
            bmux_html_models::RuleAxis::Vertical => {
                self.start.row..self.start.row.saturating_add(self.length)
            }
        }
    }

    fn moved(&self, by: i32) -> Option<Self> {
        let mut start = self.start;
        start.row = move_row(start.row, by)?;
        Some(Self {
            start,
            clip: move_clip(self.clip, by).ok()?,
            ..*self
        })
    }

    fn slid(&self, by: i32, clip: Option<CellRect>) -> Option<Self> {
        let mut start = self.start;
        start.row = move_row(start.row, by)?;
        Some(Self {
            start,
            clip,
            ..*self
        })
    }

    fn clip(&self) -> Option<CellRect> {
        self.clip
    }
    fn key(&self) -> (u64, u32) {
        let axis = match self.axis {
            bmux_html_models::RuleAxis::Horizontal => 0,
            bmux_html_models::RuleAxis::Vertical => 1,
        };
        (u64::from(self.length) << 1 | axis, self.start.col)
    }
}

impl Rows for TextRun {
    fn rows(&self) -> Range<u32> {
        self.origin.row..self.origin.row + 1
    }

    fn moved(&self, by: i32) -> Option<Self> {
        let mut origin = self.origin;
        origin.row = move_row(origin.row, by)?;
        Some(Self {
            origin,
            clip: move_clip(self.clip, by).ok()?,
            ..self.clone()
        })
    }

    fn slid(&self, by: i32, clip: Option<CellRect>) -> Option<Self> {
        let mut origin = self.origin;
        origin.row = move_row(origin.row, by)?;
        Some(Self {
            origin,
            clip,
            ..self.clone()
        })
    }

    fn clip(&self) -> Option<CellRect> {
        self.clip
    }
    fn key(&self) -> (u64, u32) {
        (self.node.0, self.origin.col)
    }
}

impl Rows for RasterIsland {
    fn rows(&self) -> Range<u32> {
        self.rect.rows()
    }

    fn moved(&self, by: i32) -> Option<Self> {
        Some(Self {
            rect: move_rect(self.rect, by)?,
            clip: move_clip(self.clip, by).ok()?,
            ..self.clone()
        })
    }

    fn slid(&self, by: i32, clip: Option<CellRect>) -> Option<Self> {
        Some(Self {
            rect: move_rect(self.rect, by)?,
            clip,
            ..self.clone()
        })
    }

    fn clip(&self) -> Option<CellRect> {
        self.clip
    }
    fn key(&self) -> (u64, u32) {
        (self.node.0, self.rect.col)
    }
}

/// The items of `base` touching rows `rows - by`, moved `by` rows (as a band of
/// those rows would list them), or `None` when one would leave the document.
fn shifted_content(base: &LayoutSnapshot, rows: &Range<u32>, by: i32) -> Option<BandContent> {
    fn pick<T: Clone + PartialEq + Rows>(
        base: &LayoutSnapshot,
        items: &[T],
        indexes: impl Fn(&Band) -> &[u32],
        source: &Range<u32>,
        by: i32,
    ) -> Option<Vec<T>> {
        let touches = |item: &T| {
            let r = item.rows();
            if r.is_empty() {
                source.contains(&r.start)
            } else {
                r.start < source.end && r.end > source.start
            }
        };
        let mut picked: Vec<u32> = base
            .bands
            .iter()
            .filter(|band| band.rows.start < source.end && band.rows.end > source.start)
            .flat_map(|band| indexes(band).iter().copied())
            .filter(|&index| items.get(index as usize).is_some_and(touches))
            .collect();
        picked.sort_unstable();
        picked.dedup();
        picked
            .into_iter()
            .map(|index| items[index as usize].moved(by))
            .collect()
    }
    let source = rows.start.checked_add_signed(-by)?..rows.end.checked_add_signed(-by)?;
    Some(BandContent {
        rows: rows.clone(),
        signature: 0,
        boxes: pick(base, &base.boxes, |b| &b.boxes, &source, by)?,
        rules: pick(base, &base.rules, |b| &b.rules, &source, by)?,
        runs: pick(base, &base.runs, |b| &b.runs, &source, by)?,
        islands: pick(base, &base.islands, |b| &b.islands, &source, by)?,
    })
}

/// Add `items` to `pool`, reusing the entries of the previous band equal to
/// them (an item spanning several bands is listed in each), and return their
/// indexes.
fn intern<T: Clone + PartialEq>(pool: &mut Vec<T>, items: &[T], previous: &[u32]) -> Vec<u32> {
    items
        .iter()
        .map(|item| {
            previous
                .iter()
                .copied()
                .find(|&index| pool.get(index as usize) == Some(item))
                .unwrap_or_else(|| {
                    pool.push(item.clone());
                    u32::try_from(pool.len() - 1).unwrap_or(u32::MAX)
                })
        })
        .collect()
}

/// The clusters of a run of `text` whose characters each take one column.
fn plain_clusters(text: &str) -> Vec<bmux_html_models::TextCluster> {
    text.char_indices()
        .zip(0_u32..)
        .map(|((at, ch), column)| {
            let start = u32::try_from(at).unwrap_or(u32::MAX);
            bmux_html_models::TextCluster {
                offset: column,
                width: 1,
                text: start..start.saturating_add(u32::try_from(ch.len_utf8()).unwrap_or(4)),
            }
        })
        .collect()
}

/// Leave out a run's clusters when they are one column per character (most
/// text): [`expand_run`] puts them back. They are most of a run's bytes.
fn compact_run(run: &mut TextRun) {
    if !run.text.is_empty() && run.clusters == plain_clusters(&run.text) {
        run.clusters = Vec::new();
    }
}

/// Put back the clusters [`compact_run`] left out (a run of text has some).
fn expand_run(run: &mut TextRun) {
    if run.clusters.is_empty() && !run.text.is_empty() {
        run.clusters = plain_clusters(&run.text);
    }
}

/// A band update with the runs it carries compacted ([`compact_run`]).
fn compact_band(mut update: BandUpdate) -> BandUpdate {
    match &mut update {
        BandUpdate::Paint(content) => content.runs.iter_mut().for_each(compact_run),
        BandUpdate::Patch(patch) => {
            for run in &mut patch.runs {
                if let ItemRun::New(runs) = run {
                    runs.iter_mut().for_each(compact_run);
                }
            }
        }
        BandUpdate::Keep(_) | BandUpdate::Shift { .. } => {}
    }
    update
}

/// `items` as runs of `old` (the base band's list) as they were or slid by one
/// of `slides`, and new items, with how many come from `old`.
fn patch_items<T: Clone + PartialEq + Rows>(
    items: &[T],
    old: &[T],
    slides: &[i32],
) -> (Vec<ItemRun<T>>, usize) {
    // Old items by what tells them apart wherever they moved.
    let mut by_key: BTreeMap<(u64, u32), Vec<u32>> = BTreeMap::new();
    for (index, item) in old.iter().enumerate() {
        by_key
            .entry(item.key())
            .or_default()
            .push(u32::try_from(index).unwrap_or(u32::MAX));
    }
    let candidates = |item: &T| by_key.get(&item.key()).map_or(&[][..], Vec::as_slice);
    let find_exact = |item: &T| {
        candidates(item)
            .iter()
            .copied()
            .find(|&i| old[i as usize] == *item)
    };
    // A pane that scrolled moves the clips of the panes inside it too.
    let find_slid = |item: &T, by: i32| {
        candidates(item)
            .iter()
            .copied()
            .find(|&i| old[i as usize].slid(by, item.clip()).as_ref() == Some(item))
    };
    let mut out: Vec<ItemRun<T>> = Vec::new();
    let mut reused = 0;
    for item in items {
        // The next item of the current run, first.
        let continues = match out.last() {
            Some(ItemRun::Base { from, count }) => {
                old.get((from + count) as usize).is_some_and(|o| o == item)
            }
            Some(ItemRun::Slid {
                from,
                count,
                by,
                clip,
            }) => old
                .get((from + count) as usize)
                .is_some_and(|o| o.slid(*by, *clip).as_ref() == Some(item)),
            _ => false,
        };
        if continues {
            if let Some(ItemRun::Base { count, .. } | ItemRun::Slid { count, .. }) = out.last_mut()
            {
                *count += 1;
            }
            reused += 1;
            continue;
        }
        let found = find_exact(item).map(|from| (from, 0)).or_else(|| {
            slides
                .iter()
                .find_map(|&by| find_slid(item, by).map(|from| (from, by)))
        });
        match found {
            Some((from, 0)) => out.push(ItemRun::Base { from, count: 1 }),
            Some((from, by)) => out.push(ItemRun::Slid {
                from,
                count: 1,
                by,
                clip: item.clip(),
            }),
            None => {
                if let Some(ItemRun::New(new)) = out.last_mut() {
                    new.push(item.clone());
                } else {
                    out.push(ItemRun::New(vec![item.clone()]));
                }
                continue;
            }
        }
        reused += 1;
    }
    (out, reused)
}

/// The items `runs` describe, from `old` (the base band's list).
fn patched_items<T: Clone + Rows>(runs: &[ItemRun<T>], old: &[T]) -> Option<Vec<T>> {
    let mut out = Vec::new();
    for run in runs {
        match run {
            ItemRun::Base { from, count } => {
                out.extend_from_slice(old.get(*from as usize..(*from + *count) as usize)?);
            }
            ItemRun::Slid {
                from,
                count,
                by,
                clip,
            } => {
                for item in old.get(*from as usize..(*from + *count) as usize)? {
                    out.push(item.slid(*by, *clip)?);
                }
            }
            ItemRun::New(items) => out.extend_from_slice(items),
        }
    }
    Some(out)
}

/// An item of a header list: an element's, placed on rows.
trait Placed: Clone + PartialEq {
    fn node(&self) -> NodeId;
    /// The item moved `by` rows (`None` when it would leave the document).
    fn moved(&self, by: i32) -> Option<Self>;
}

impl Placed for LinkRegion {
    fn node(&self) -> NodeId {
        self.node
    }

    fn moved(&self, by: i32) -> Option<Self> {
        Some(Self {
            rects: self
                .rects
                .iter()
                .map(|&rect| move_rect(rect, by))
                .collect::<Option<_>>()?,
            ..self.clone()
        })
    }
}

impl Placed for Focusable {
    fn node(&self) -> NodeId {
        self.node
    }

    fn moved(&self, by: i32) -> Option<Self> {
        Some(Self {
            rect: move_rect(self.rect, by)?,
            ..self.clone()
        })
    }
}

impl Placed for Anchor {
    fn node(&self) -> NodeId {
        self.node
    }

    fn moved(&self, by: i32) -> Option<Self> {
        Some(Self {
            rect: move_rect(self.rect, by)?,
            ..self.clone()
        })
    }
}

/// `items` as runs of `old` (the base frame's list), found by element, as they
/// were or moved by one of `slides`, and new items; `None` when the list is
/// short or mostly new (sent whole then).
fn patch_list<T: Placed>(items: &[T], old: &[T], slides: &[i32]) -> Option<Vec<ItemRun<T>>> {
    if items.len() < 4 {
        return None;
    }
    let mut by_node: BTreeMap<NodeId, Vec<u32>> = BTreeMap::new();
    for (index, item) in old.iter().enumerate() {
        by_node
            .entry(item.node())
            .or_default()
            .push(u32::try_from(index).unwrap_or(u32::MAX));
    }
    let mut out: Vec<ItemRun<T>> = Vec::new();
    let mut reused = 0;
    for item in items {
        let continues = match out.last() {
            Some(ItemRun::Base { from, count }) => {
                old.get((from + count) as usize).is_some_and(|o| o == item)
            }
            Some(ItemRun::Slid {
                from, count, by, ..
            }) => old
                .get((from + count) as usize)
                .is_some_and(|o| o.moved(*by).as_ref() == Some(item)),
            _ => false,
        };
        if continues {
            if let Some(ItemRun::Base { count, .. } | ItemRun::Slid { count, .. }) = out.last_mut()
            {
                *count += 1;
            }
            reused += 1;
            continue;
        }
        let candidates = by_node.get(&item.node()).map_or(&[][..], Vec::as_slice);
        let found = candidates.iter().find_map(|&from| {
            let o = &old[from as usize];
            if o == item {
                return Some((from, 0));
            }
            slides
                .iter()
                .find(|&&by| o.moved(by).as_ref() == Some(item))
                .map(|&by| (from, by))
        });
        match found {
            Some((from, 0)) => out.push(ItemRun::Base { from, count: 1 }),
            Some((from, by)) => out.push(ItemRun::Slid {
                from,
                count: 1,
                by,
                clip: None,
            }),
            None => {
                if let Some(ItemRun::New(new)) = out.last_mut() {
                    new.push(item.clone());
                } else {
                    out.push(ItemRun::New(vec![item.clone()]));
                }
                continue;
            }
        }
        reused += 1;
    }
    (reused * 2 >= items.len()).then_some(out)
}

/// The list `runs` describe, from `old` (the base frame's list).
fn patched_list<T: Placed>(runs: &[ItemRun<T>], old: &[T]) -> Option<Vec<T>> {
    let mut out = Vec::new();
    for run in runs {
        match run {
            ItemRun::Base { from, count } => {
                out.extend_from_slice(old.get(*from as usize..(*from + *count) as usize)?);
            }
            ItemRun::Slid {
                from, count, by, ..
            } => {
                for item in old.get(*from as usize..(*from + *count) as usize)? {
                    out.push(item.moved(*by)?);
                }
            }
            ItemRun::New(items) => out.extend_from_slice(items),
        }
    }
    Some(out)
}

/// The header of `snapshot`, its lists patched against `base`'s where that is
/// smaller.
fn header(
    snapshot: &LayoutSnapshot,
    base: Option<&LayoutSnapshot>,
    slides: &[i32],
) -> VisualHeader {
    fn list<T: Placed>(
        new: &[T],
        old: Option<&[T]>,
        slides: &[i32],
        patch: &mut Option<Vec<ItemRun<T>>>,
    ) -> Vec<T> {
        *patch = old.and_then(|old| patch_list(new, old, slides));
        if patch.is_some() {
            Vec::new()
        } else {
            new.to_vec()
        }
    }
    let mut patch = HeaderPatch::default();
    let links = list(
        &snapshot.links,
        base.map(|b| &b.links[..]),
        slides,
        &mut patch.links,
    );
    let focusables = list(
        &snapshot.focusables,
        base.map(|b| &b.focusables[..]),
        slides,
        &mut patch.focusables,
    );
    let anchors = list(
        &snapshot.anchors,
        base.map(|b| &b.anchors[..]),
        slides,
        &mut patch.anchors,
    );
    patch.scroll_containers_kept = !snapshot.scroll_containers.is_empty()
        && base.is_some_and(|b| b.scroll_containers == snapshot.scroll_containers);
    VisualHeader {
        viewport: snapshot.viewport,
        cols: snapshot.cols,
        rows: snapshot.rows,
        title: snapshot.title.clone(),
        links,
        focusables,
        anchors,
        error: snapshot.error.clone(),
        streaming: snapshot.streaming,
        scroll_containers: if patch.scroll_containers_kept {
            Vec::new()
        } else {
            snapshot.scroll_containers.clone()
        },
        patch,
        root_rows: snapshot.root_rows.clone(),
        pending: snapshot.pending,
    }
}

/// How far the base frame's scroll panes moved their content: the rows each
/// pane that scrolled vertically slid its items by.
fn pane_slides(snapshot: &LayoutSnapshot, base: &LayoutSnapshot) -> Vec<i32> {
    let mut slides = Vec::new();
    for pane in &snapshot.scroll_containers {
        let Some(old) = base
            .scroll_containers
            .iter()
            .find(|old| old.node == pane.node)
        else {
            continue;
        };
        let by = i64::from(old.offset.row) - i64::from(pane.offset.row);
        if let Ok(by) = i32::try_from(by)
            && by != 0
            && !slides.contains(&by)
        {
            slides.push(by);
        }
    }
    slides
}

/// `content` as a patch of band `index` of `base`, when most of its items are
/// the base band's.
fn patch_band(
    content: &BandContent,
    base: &LayoutSnapshot,
    index: usize,
    slides: &[i32],
) -> Option<BandPatch> {
    let old = band_content(base, base.bands.get(index)?);
    let (boxes, a) = patch_items(&content.boxes, &old.boxes, slides);
    let (rules, b) = patch_items(&content.rules, &old.rules, slides);
    let (runs, c) = patch_items(&content.runs, &old.runs, slides);
    let (islands, d) = patch_items(&content.islands, &old.islands, slides);
    let total =
        content.boxes.len() + content.rules.len() + content.runs.len() + content.islands.len();
    ((a + b + c + d) * 2 >= total).then(|| BandPatch {
        rows: content.rows.clone(),
        signature: content.signature,
        base: u32::try_from(index).unwrap_or(u32::MAX),
        boxes,
        rules,
        runs,
        islands,
    })
}

impl VisualFrame {
    /// The whole of `snapshot` as frame `generation`.
    #[must_use]
    pub fn full(snapshot: &LayoutSnapshot, generation: u64) -> Self {
        Self::delta(snapshot, generation, None)
    }

    /// `snapshot` as frame `generation`, keeping the bands of `base` (a frame
    /// id and its snapshot) that paint the same.
    #[must_use]
    pub fn delta(
        snapshot: &LayoutSnapshot,
        generation: u64,
        base: Option<(u64, &LayoutSnapshot)>,
    ) -> Self {
        // Content above that grew or shrank moves what follows by that many rows.
        let by = base
            .map(|(_, base)| i64::from(snapshot.rows) - i64::from(base.rows))
            .and_then(|by| i32::try_from(by).ok())
            .filter(|&by| by != 0);
        let slides = base.map_or_else(Vec::new, |(_, base)| pane_slides(snapshot, base));
        let bands = snapshot
            .bands
            .iter()
            .enumerate()
            .map(|(index, band)| {
                let kept = base.and_then(|(_, base)| {
                    base.bands
                        .get(index)
                        .filter(|old| old.rows == band.rows && old.signature == band.signature)
                });
                if kept.is_some() {
                    return BandUpdate::Keep(u32::try_from(index).unwrap_or(u32::MAX));
                }
                let content = band_content(snapshot, band);
                let moved = base.zip(by).filter(|&((_, base), by)| {
                    shifted_content(base, &band.rows, by).is_some_and(|shifted| {
                        shifted.boxes == content.boxes
                            && shifted.rules == content.rules
                            && shifted.runs == content.runs
                            && shifted.islands == content.islands
                    })
                });
                if let Some((_, by)) = moved {
                    return BandUpdate::Shift {
                        rows: band.rows.clone(),
                        by,
                        signature: band.signature,
                    };
                }
                base.and_then(|(_, base)| patch_band(&content, base, index, &slides))
                    .map_or(BandUpdate::Paint(content), BandUpdate::Patch)
            })
            .map(compact_band)
            .collect();
        Self {
            generation,
            base: base.map(|(generation, _)| generation),
            header: header(snapshot, base.map(|(_, base)| base), &slides),
            bands,
        }
    }

    /// The rows the frame moved from its base frame ([`BandUpdate::Shift`]
    /// bands, when they run together with one move), and how far.
    #[must_use]
    pub fn shifted(&self) -> Option<(Range<u32>, i32)> {
        let mut out: Option<(Range<u32>, i32)> = None;
        for update in &self.bands {
            if let BandUpdate::Shift { rows, by, .. } = update {
                match &mut out {
                    None => out = Some((rows.clone(), *by)),
                    Some((range, moved)) if *moved == *by && adjoins(range, rows) => {
                        range.end = rows.end;
                    }
                    Some(_) => return None,
                }
            }
        }
        out
    }

    /// How many bands the frame carries items of (painted or patched).
    #[must_use]
    pub fn painted_bands(&self) -> usize {
        self.bands
            .iter()
            .filter(|band| matches!(band, BandUpdate::Paint(_) | BandUpdate::Patch(_)))
            .count()
    }

    /// Rebuild the snapshot, taking kept bands from `base` (the snapshot of
    /// frame [`Self::base`]).
    ///
    /// # Errors
    ///
    /// * The frame is a delta and `base` is `None`.
    /// * A kept band is not in `base`.
    pub fn apply(&self, base: Option<&LayoutSnapshot>) -> Result<LayoutSnapshot, VisualFrameError> {
        if self.base.is_some() && base.is_none() {
            return Err(VisualFrameError::MissingBase);
        }
        let mut header = self.header.clone();
        let patch = std::mem::take(&mut header.patch);
        if patch != HeaderPatch::default() {
            let base = base.ok_or(VisualFrameError::MissingBase)?;
            if let Some(runs) = &patch.links {
                header.links = patched_list(runs, &base.links).ok_or(VisualFrameError::BadPatch)?;
            }
            if let Some(runs) = &patch.focusables {
                header.focusables =
                    patched_list(runs, &base.focusables).ok_or(VisualFrameError::BadPatch)?;
            }
            if let Some(runs) = &patch.anchors {
                header.anchors =
                    patched_list(runs, &base.anchors).ok_or(VisualFrameError::BadPatch)?;
            }
            if patch.scroll_containers_kept {
                header.scroll_containers.clone_from(&base.scroll_containers);
            }
        }
        let mut snapshot = LayoutSnapshot {
            viewport: header.viewport,
            cols: header.cols,
            rows: header.rows,
            title: header.title,
            links: header.links,
            focusables: header.focusables,
            anchors: header.anchors,
            error: header.error,
            streaming: header.streaming,
            scroll_containers: header.scroll_containers,
            root_rows: header.root_rows,
            pending: header.pending,
            ..LayoutSnapshot::default()
        };
        let mut previous = Band::default();
        for update in &self.bands {
            let content: Cow<'_, BandContent> = match update {
                BandUpdate::Paint(content) => {
                    let mut content = content.clone();
                    content.runs.iter_mut().for_each(expand_run);
                    Cow::Owned(content)
                }
                BandUpdate::Shift {
                    rows,
                    by,
                    signature,
                } => {
                    let base = base.ok_or(VisualFrameError::MissingBase)?;
                    let mut content =
                        shifted_content(base, rows, *by).ok_or(VisualFrameError::BadShift)?;
                    content.signature = *signature;
                    Cow::Owned(content)
                }
                BandUpdate::Patch(patch) => {
                    let base = base.ok_or(VisualFrameError::MissingBase)?;
                    let band = base
                        .bands
                        .get(patch.base as usize)
                        .ok_or(VisualFrameError::UnknownBand(patch.base))?;
                    let old = band_content(base, band);
                    let items = || {
                        Some(BandContent {
                            rows: patch.rows.clone(),
                            signature: patch.signature,
                            boxes: patched_items(&patch.boxes, &old.boxes)?,
                            rules: patched_items(&patch.rules, &old.rules)?,
                            runs: {
                                let mut runs = patched_items(&patch.runs, &old.runs)?;
                                runs.iter_mut().for_each(expand_run);
                                runs
                            },
                            islands: patched_items(&patch.islands, &old.islands)?,
                        })
                    };
                    Cow::Owned(items().ok_or(VisualFrameError::BadPatch)?)
                }
                BandUpdate::Keep(index) => {
                    let base = base.ok_or(VisualFrameError::MissingBase)?;
                    let band = base
                        .bands
                        .get(*index as usize)
                        .ok_or(VisualFrameError::UnknownBand(*index))?;
                    Cow::Owned(band_content(base, band))
                }
            };
            let band = Band {
                rows: content.rows.clone(),
                boxes: intern(&mut snapshot.boxes, &content.boxes, &previous.boxes),
                rules: intern(&mut snapshot.rules, &content.rules, &previous.rules),
                runs: intern(&mut snapshot.runs, &content.runs, &previous.runs),
                islands: intern(&mut snapshot.islands, &content.islands, &previous.islands),
                signature: content.signature,
            };
            snapshot.bands.push(band.clone());
            previous = band;
        }
        Ok(snapshot)
    }
}

/// The active native tab's visual page after a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualUpdate {
    /// The tab.
    pub tab_id: TabId,
    /// Its current URL.
    pub url: String,
    /// Its current title.
    pub title: String,
    /// The layout, relative to the request's base frame when possible.
    pub frame: VisualFrame,
    /// The element the document has focused.
    pub focus: Option<NodeId>,
    /// Whether the request navigated the tab to a new document.
    pub navigated: bool,
    /// Something to tell the user (an action the native backend cannot
    /// carry out yet, for example).
    pub notice: Option<String>,
    /// Cells to scroll into view (a same-document fragment link).
    pub reveal: Option<CellRect>,
    /// Matches of the request's `find` query in this frame, in document
    /// order (empty without a query).
    pub matches: Vec<VisualMatch>,
    /// The document has timers or animation frames scheduled: ask for the
    /// next frame after this many milliseconds to see them run. The daemon
    /// keeps ticking the tab between requests while they keep coming.
    pub wake_ms: Option<u32>,
    /// Pixels of the islands the request asked for (see [`VisualImages`]),
    /// each with its content hash; pixels are left out when the client
    /// already holds that hash.
    pub rasters: Vec<IslandRaster>,
    /// Scrolling the request asked for that the document's own scroll panes
    /// could not take: the client scrolls its view of the page by it.
    #[serde(default)]
    pub unconsumed_scroll: Option<ScrollRequest>,
}

/// The raster islands a client wants pixels for, sent with a visual request
/// by clients that can show terminal images.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualImages {
    /// Islands (of the frame being built) to draw, usually those in view.
    pub want: Vec<IslandId>,
    /// Content hashes of the island pixels the client holds; pixels with
    /// one of these hashes are not resent.
    pub held: Vec<u64>,
}

/// One island's pixels in a visual frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IslandRaster {
    /// The island.
    pub island: IslandId,
    /// Content hash of its pixels.
    pub hash: u64,
    /// The pixels, unless the client holds `hash` already.
    pub pixels: Option<RasterImage>,
}

/// One match of a find query in a frame, found by the engine in the laid
/// out text (ASCII case-insensitive; matches may wrap across lines of one
/// block).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualMatch {
    /// The block whose text matched.
    pub context: NodeId,
    /// Byte range of the match in the block's text.
    pub source: Range<u32>,
    /// The cells the match covers, one rectangle per row, in document cells.
    /// For a `hidden` match, where it shows once its scroll panes scroll to it.
    pub rects: Vec<CellRect>,
    /// The match is inside a scroll pane that has scrolled it away (or clips
    /// it): [`crate::Request::VisualRevealMatch`] scrolls the pane to it.
    #[serde(default)]
    pub hidden: bool,
}

impl VisualMatch {
    /// The first row the match covers.
    #[must_use]
    pub fn row(&self) -> u32 {
        self.rects.iter().map(|rect| rect.row).min().unwrap_or(0)
    }

    /// The smallest rectangle covering the match.
    #[must_use]
    pub fn bounds(&self) -> CellRect {
        self.rects
            .iter()
            .copied()
            .reduce(|a, b| {
                let col = a.col.min(b.col);
                let row = a.row.min(b.row);
                let right = (a.col + a.width).max(b.col + b.width);
                let bottom = (a.row + a.height).max(b.row + b.height);
                CellRect::new(col, row, right - col, bottom - row)
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use bmux_html_models::{
        Band, CellPoint, CellRect, ComputedStyle, FocusRole, Focusable, LayoutBox, LayoutSnapshot,
        LinkRegion, NodeId, TextCluster, TextRun, Viewport,
    };

    use super::{BandUpdate, ItemRun, VisualFrame, VisualFrameError};

    fn run(node: u64, row: u32, text: &str) -> TextRun {
        let clusters = text
            .char_indices()
            .map(|(offset, ch)| TextCluster {
                offset: u32::try_from(offset).unwrap(),
                width: 1,
                text: u32::try_from(offset).unwrap()
                    ..u32::try_from(offset + ch.len_utf8()).unwrap(),
            })
            .collect();
        TextRun {
            node: NodeId(node),
            context: NodeId(node),
            origin: CellPoint::new(0, row),
            text: text.to_string(),
            clusters,
            source: 0..u32::try_from(text.len()).unwrap(),
            style: bmux_html_models::TextStyle::default(),
            background: None,
            link: None,
            kind: bmux_html_models::TextRunKind::Content,
            clip: None,
        }
    }

    /// Two bands of two rows; one box spans both, each band has a run.
    pub fn snapshot(second: &str) -> LayoutSnapshot {
        let frame = LayoutBox {
            node: NodeId(1),
            rect: CellRect::new(0, 0, 20, 4),
            style: ComputedStyle::default(),
            clip: None,
        };
        LayoutSnapshot {
            viewport: Some(Viewport::new(20, 4)),
            cols: 20,
            rows: 4,
            title: Some("Visual".to_string()),
            boxes: vec![frame],
            runs: vec![run(2, 0, "first band"), run(3, 2, second)],
            links: vec![LinkRegion {
                node: NodeId(2),
                href: "https://example.com/".into(),
                rects: vec![CellRect::new(0, 0, 10, 1)],
            }],
            focusables: vec![Focusable {
                node: NodeId(2),
                rect: CellRect::new(0, 0, 10, 1),
                role: FocusRole::Link,
                tab_index: 0,
            }],
            bands: vec![
                Band {
                    rows: 0..2,
                    boxes: vec![0],
                    runs: vec![0],
                    signature: 11,
                    ..Band::default()
                },
                Band {
                    rows: 2..4,
                    boxes: vec![0],
                    runs: vec![1],
                    signature: if second == "second band" { 22 } else { 33 },
                    ..Band::default()
                },
            ],
            ..LayoutSnapshot::default()
        }
    }

    #[test]
    fn scroll_panes_and_unconsumed_scroll_survive_the_wire() {
        use super::{ScrollRequest, VisualMatch, VisualUpdate};
        use bmux_html_models::{CellPoint, ScrollContainer, ScrollGranularity};
        use trowser_session_models::TabId;

        let mut original = snapshot("second band");
        original.scroll_containers.push(ScrollContainer {
            node: NodeId(9),
            rect: CellRect::new(0, 1, 20, 3),
            clip: None,
            offset: CellPoint::new(0, 4),
            extent: CellPoint::new(20, 40),
            scrolls_x: false,
            scrolls_y: true,
        });
        let frame = VisualFrame::full(&original, 1);
        let update = VisualUpdate {
            tab_id: TabId::new("tab-1"),
            url: "https://example.com/".to_string(),
            title: "Visual".to_string(),
            frame,
            focus: None,
            navigated: false,
            notice: None,
            reveal: None,
            matches: vec![VisualMatch {
                context: NodeId(5),
                source: 0..4,
                rects: vec![CellRect::new(1, 30, 4, 1)],
                hidden: true,
            }],
            wake_ms: None,
            rasters: Vec::new(),
            unconsumed_scroll: Some(ScrollRequest {
                delta_cols: 0,
                delta_rows: -1,
                granularity: ScrollGranularity::Page,
            }),
        };
        let bytes = bmux_codec::to_vec(&update).expect("encode");
        let decoded: VisualUpdate = bmux_codec::from_bytes(&bytes).expect("decode");
        assert_eq!(decoded, update);
        let rebuilt = decoded.frame.apply(None).expect("apply");
        assert_eq!(rebuilt.scroll_containers, original.scroll_containers);
    }

    #[test]
    fn a_whole_frame_rebuilds_the_snapshot() {
        let original = snapshot("second band");
        let frame = VisualFrame::full(&original, 1);
        assert_eq!(frame.base, None);
        assert_eq!(frame.painted_bands(), 2);
        let rebuilt = frame.apply(None).expect("apply");
        // The box spanning both bands is shared, not duplicated.
        assert_eq!(rebuilt, original);
    }

    #[test]
    fn a_delta_carries_only_changed_bands() {
        let base = snapshot("second band");
        let next = snapshot("edited band");
        let frame = VisualFrame::delta(&next, 2, Some((1, &base)));
        assert_eq!(frame.base, Some(1));
        assert_eq!(frame.bands[0], BandUpdate::Keep(0));
        // The box spanning both bands comes from the base band; the edited run is new.
        let BandUpdate::Patch(patch) = &frame.bands[1] else {
            panic!("{:?}", frame.bands[1]);
        };
        assert_eq!(patch.boxes, vec![ItemRun::Base { from: 0, count: 1 }]);
        assert!(
            matches!(&patch.runs[..], [ItemRun::New(runs)] if runs[0].text == "edited band"),
            "{:?}",
            patch.runs
        );
        assert_eq!(frame.painted_bands(), 1);
        assert_eq!(frame.apply(Some(&base)).expect("apply"), next);
        assert_eq!(frame.apply(None), Err(VisualFrameError::MissingBase));
        assert_eq!(
            frame.apply(Some(&LayoutSnapshot::default())),
            Err(VisualFrameError::UnknownBand(0))
        );
    }

    /// Runs `texts` one per band of two rows, from row `top`, with `extra` bands above.
    fn banded(texts: &[&str], top: u32) -> LayoutSnapshot {
        let mut snapshot = LayoutSnapshot {
            cols: 20,
            rows: top + 2 * u32::try_from(texts.len()).unwrap(),
            ..LayoutSnapshot::default()
        };
        let first = top / 2;
        for band in 0..first {
            snapshot.bands.push(Band {
                rows: band * 2..band * 2 + 2,
                signature: 99,
                ..Band::default()
            });
        }
        for (index, text) in texts.iter().enumerate() {
            let row = top + 2 * u32::try_from(index).unwrap();
            snapshot.runs.push(run(10 + index as u64, row, text));
            snapshot.bands.push(Band {
                rows: row..row + 2,
                runs: vec![u32::try_from(snapshot.runs.len() - 1).unwrap()],
                signature: u64::from(row) * 1000 + index as u64,
                ..Band::default()
            });
        }
        snapshot
    }

    #[test]
    fn bands_that_only_moved_are_sent_as_a_shift() {
        let base = banded(&["a", "b", "c"], 0);
        let mut next = banded(&["a", "b", "c"], 2);
        // Something new above them.
        next.runs.insert(0, run(9, 0, "new"));
        next.bands[0].runs = vec![0];
        for band in &mut next.bands[1..] {
            band.runs = band.runs.iter().map(|index| index + 1).collect();
        }
        let frame = VisualFrame::delta(&next, 2, Some((1, &base)));
        assert!(matches!(frame.bands[0], BandUpdate::Paint(_)));
        assert!(
            frame.bands[1..]
                .iter()
                .all(|band| matches!(band, BandUpdate::Shift { by: 2, .. })),
            "{:?}",
            frame.bands
        );
        assert_eq!(frame.shifted(), Some((2..8, 2)));
        assert_eq!(frame.painted_bands(), 1);
        assert_eq!(frame.apply(Some(&base)).expect("apply"), next);
        // Shifted bands survive the wire.
        let encoded = bmux_codec::to_vec(&frame).expect("encode");
        let decoded: VisualFrame = bmux_codec::from_bytes(&encoded).expect("decode");
        assert_eq!(decoded, frame);
        // Moving up works too; moving out of the document does not shift.
        let back = VisualFrame::delta(&base, 3, Some((2, &next)));
        assert_eq!(back.apply(Some(&next)).expect("apply"), base);
        assert_eq!(back.shifted(), Some((0..6, -2)));
    }

    /// One band of eight rows: a header run outside any pane, and a pane (rows
    /// 2..8, scrolled `offset` rows) whose runs are lines `offset..offset + 6`.
    fn pane(offset: u32) -> LayoutSnapshot {
        let clip = CellRect::new(0, 2, 20, 6);
        let mut snapshot = LayoutSnapshot {
            cols: 20,
            rows: 8,
            links: (3..7)
                .map(|node| LinkRegion {
                    node: NodeId(node),
                    href: "#top".into(),
                    rects: vec![CellRect::new(0, 0, 6, 1)],
                })
                .collect(),
            ..LayoutSnapshot::default()
        };
        snapshot.runs.push(run(1, 0, "header"));
        for line in offset..offset + 6 {
            let mut text = run(
                100 + u64::from(line),
                2 + line - offset,
                &format!("line {line}"),
            );
            text.clip = Some(clip);
            snapshot.runs.push(text);
        }
        snapshot
            .scroll_containers
            .push(bmux_html_models::ScrollContainer {
                node: NodeId(2),
                rect: clip,
                clip: None,
                offset: bmux_html_models::CellPoint::new(0, offset),
                extent: bmux_html_models::CellPoint::new(20, 40),
                scrolls_x: false,
                scrolls_y: true,
            });
        snapshot.bands.push(Band {
            rows: 0..8,
            runs: (0..7).collect(),
            signature: u64::from(offset),
            ..Band::default()
        });
        snapshot
    }

    #[test]
    fn a_scrolled_pane_is_sent_as_its_new_lines_and_header_lists_as_patches() {
        let base = pane(0);
        let next = pane(1);
        let frame = VisualFrame::delta(&next, 2, Some((1, &base)));
        let BandUpdate::Patch(patch) = &frame.bands[0] else {
            panic!("{:?}", frame.bands);
        };
        // The header as it was, five lines slid up and one new line.
        assert_eq!(
            patch.runs,
            vec![
                ItemRun::Base { from: 0, count: 1 },
                ItemRun::Slid {
                    from: 2,
                    count: 5,
                    by: -1,
                    clip: Some(CellRect::new(0, 2, 20, 6)),
                },
                // Its clusters (one column per character) are left out on the wire.
                ItemRun::New(vec![TextRun {
                    clusters: Vec::new(),
                    ..next.runs[6].clone()
                }]),
            ]
        );
        assert_eq!(
            frame.header.patch.links,
            Some(vec![ItemRun::Base { from: 0, count: 4 }])
        );
        assert_eq!(frame.header.links, Vec::new());
        assert!(
            !frame.header.patch.scroll_containers_kept,
            "the pane scrolled"
        );
        assert_eq!(frame.apply(Some(&base)).expect("apply"), next);
        let encoded = bmux_codec::to_vec(&frame).expect("encode");
        let decoded: VisualFrame = bmux_codec::from_bytes(&encoded).expect("decode");
        assert_eq!(decoded, frame);
        let whole = bmux_codec::to_vec(&VisualFrame::full(&next, 2)).expect("encode");
        assert!(
            encoded.len() * 2 < whole.len(),
            "{} vs {}",
            encoded.len(),
            whole.len()
        );
        // Kept lists need the base frame.
        assert_eq!(frame.apply(None), Err(VisualFrameError::MissingBase));
    }
}
