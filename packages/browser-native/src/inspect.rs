//! Page inspection on the native engine: the DOM, computed styles and border
//! boxes in the backend-neutral shapes of [`trowser_browser::inspect`], for
//! differential testing against Chromium.

use bmux_html::models::{CellPixels, NodeId, Viewport};
use bmux_html::{NodeKind, Page};
use trowser_browser::{InspectRequest, InspectedElement, InspectedNode, PxRect};

/// Deepest element nesting walked; deeper subtrees are cut off.
const MAX_DEPTH: usize = 512;

/// The engine viewport an inspection lays the document out on: the
/// request's CSS pixel size on the default cell grid, so cell rectangles
/// scale back to CSS pixels exactly.
#[must_use]
pub fn inspection_viewport(request: &InspectRequest) -> Viewport {
    let cell = CellPixels::DEFAULT;
    let cells = |px: u32, cell: u16| {
        u16::try_from((px / u32::from(cell.max(1))).max(1)).unwrap_or(u16::MAX)
    };
    Viewport::new(
        cells(request.viewport_width_px, cell.width),
        cells(request.viewport_height_px, cell.height),
    )
    .with_cell_px(cell)
}

/// Report the document element of a laid-out `page`, with the requested
/// computed style properties and its border boxes scaled from `cell_px`
/// cells to CSS pixels.
pub fn inspect_document(
    page: &mut dyn Page,
    properties: &[String],
    cell_px: CellPixels,
) -> Option<InspectedElement> {
    let document = page.document();
    let root = page.children(document).into_iter().find(|&node| {
        page.kind(node) == Some(NodeKind::Element)
            && page.tag_name(node).as_deref().map(str::to_ascii_lowercase) == Some("html".into())
    })?;
    Some(inspect_element(page, root, properties, cell_px, 0))
}

fn inspect_element(
    page: &mut dyn Page,
    node: NodeId,
    properties: &[String],
    cell_px: CellPixels,
    depth: usize,
) -> InspectedElement {
    let tag = page.tag_name(node).unwrap_or_default().to_ascii_lowercase();
    let attributes = page
        .attribute_names(node)
        .into_iter()
        .filter_map(|name| {
            let value = page.attribute(node, &name)?;
            Some((name.to_ascii_lowercase(), value))
        })
        .collect();
    let style = properties
        .iter()
        .filter_map(|name| {
            let value = page.computed_property(node, name)?;
            Some((name.clone(), value))
        })
        .collect();
    let rect = page.node_rect(node).map(|rect| PxRect {
        x: f64::from(rect.col) * f64::from(cell_px.width),
        y: f64::from(rect.row) * f64::from(cell_px.height),
        width: f64::from(rect.width) * f64::from(cell_px.width),
        height: f64::from(rect.height) * f64::from(cell_px.height),
    });
    let mut children = Vec::new();
    if depth < MAX_DEPTH {
        for child in page.children(node) {
            match page.kind(child) {
                Some(NodeKind::Element) => children.push(InspectedNode::Element(inspect_element(
                    page,
                    child,
                    properties,
                    cell_px,
                    depth + 1,
                ))),
                Some(NodeKind::Text) => children.push(InspectedNode::Text {
                    text: page.text_content(child),
                }),
                _ => {}
            }
        }
    }
    InspectedElement {
        tag,
        attributes,
        style,
        rect,
        children,
    }
}

#[cfg(test)]
mod tests {
    use trowser_browser::InspectRequest;

    use super::inspection_viewport;

    #[test]
    fn inspection_viewports_cover_the_requested_pixels() {
        let viewport = inspection_viewport(&InspectRequest::default());
        assert_eq!((viewport.cols, viewport.rows), (128, 48));
        assert_eq!(
            (
                u32::from(viewport.cols) * u32::from(viewport.cell_px.width),
                u32::from(viewport.rows) * u32::from(viewport.cell_px.height)
            ),
            (1024, 768)
        );
    }
}
