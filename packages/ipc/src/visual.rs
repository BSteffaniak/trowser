//! Visual page mode: the native engine's cell layout sent to the client.
//!
//! The daemon owns each native tab's document; the client paints its
//! [`LayoutSnapshot`] with `bmux_html_view`. Snapshots travel as
//! [`VisualFrame`]s: the document-wide parts ([`VisualHeader`]) plus one
//! [`BandUpdate`] per row band. A frame built against a base frame the client
//! still holds keeps every band whose rows and paint signature are unchanged
//! ([`BandUpdate::Keep`]) and only carries the items of the bands that paint
//! differently, so a keystroke in a form field sends one band, not the page.
//!
//! The layout types are `bmux_html_models`' engine-neutral snapshot models
//! (re-exported as [`layout`]); they carry no engine or protocol state.

use std::borrow::Cow;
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
}

impl std::fmt::Display for VisualFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBase => f.write_str("visual frame delta without its base frame"),
            Self::UnknownBand(index) => write!(f, "visual frame keeps unknown band {index}"),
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
                match kept {
                    Some(_) => BandUpdate::Keep(u32::try_from(index).unwrap_or(u32::MAX)),
                    None => BandUpdate::Paint(band_content(snapshot, band)),
                }
            })
            .collect();
        Self {
            generation,
            base: base.map(|(generation, _)| generation),
            header: VisualHeader {
                viewport: snapshot.viewport,
                cols: snapshot.cols,
                rows: snapshot.rows,
                title: snapshot.title.clone(),
                links: snapshot.links.clone(),
                focusables: snapshot.focusables.clone(),
                anchors: snapshot.anchors.clone(),
                error: snapshot.error.clone(),
                streaming: snapshot.streaming,
                scroll_containers: snapshot.scroll_containers.clone(),
            },
            bands,
        }
    }

    /// How many bands the frame carries the items of.
    #[must_use]
    pub fn painted_bands(&self) -> usize {
        self.bands
            .iter()
            .filter(|band| matches!(band, BandUpdate::Paint(_)))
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
        let header = self.header.clone();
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
            ..LayoutSnapshot::default()
        };
        let mut previous = Band::default();
        for update in &self.bands {
            let content = match update {
                BandUpdate::Paint(content) => Cow::Borrowed(content),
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

    use super::{BandUpdate, VisualFrame, VisualFrameError};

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
        assert!(
            matches!(&frame.bands[1], BandUpdate::Paint(content) if content.runs[0].text == "edited band")
        );
        assert_eq!(frame.painted_bands(), 1);
        assert_eq!(frame.apply(Some(&base)).expect("apply"), next);
        assert_eq!(frame.apply(None), Err(VisualFrameError::MissingBase));
        assert_eq!(
            frame.apply(Some(&LayoutSnapshot::default())),
            Err(VisualFrameError::UnknownBand(0))
        );
    }
}
