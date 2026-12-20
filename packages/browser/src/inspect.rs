//! Backend-neutral page inspection: the DOM, computed styles and box
//! geometry of a loaded page.
//!
//! Inspection exists for differential testing (`trowser_differential`): the
//! same page is loaded through two backends and their inspections are
//! compared. Every backend reports the same shapes, so no protocol or engine
//! type leaves its crate.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use trowser_render::SemanticPage;

/// The computed style properties collected per element unless a request names
/// its own list.
pub const DEFAULT_STYLE_PROPERTIES: &[&str] = &[
    "display",
    "position",
    "float",
    "visibility",
    "width",
    "height",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "font-size",
    "font-weight",
    "color",
    "background-color",
    "flex-direction",
    "flex-wrap",
    "flex-grow",
    "flex-shrink",
    "flex-basis",
    "justify-content",
    "align-items",
    "grid-template-columns",
    "grid-template-rows",
    "grid-column-start",
    "grid-column-end",
    "grid-row-start",
    "grid-row-end",
];

/// What to collect when inspecting a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InspectRequest {
    /// Layout viewport width in CSS pixels.
    pub viewport_width_px: u32,
    /// Layout viewport height in CSS pixels.
    pub viewport_height_px: u32,
    /// Computed style properties (CSS names) to collect per element.
    pub style_properties: Vec<String>,
    /// How long timers may run after the load event before the page is
    /// inspected, in milliseconds.
    pub settle_ms: u32,
}

impl Default for InspectRequest {
    fn default() -> Self {
        Self {
            viewport_width_px: 1024,
            viewport_height_px: 768,
            style_properties: DEFAULT_STYLE_PROPERTIES
                .iter()
                .map(ToString::to_string)
                .collect(),
            settle_ms: 100,
        }
    }
}

/// A rectangle in CSS pixels, relative to the document's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct PxRect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

/// One DOM node of an inspected page. Comments, doctypes and processing
/// instructions are not reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InspectedNode {
    /// An element.
    Element(InspectedElement),
    /// A text node, verbatim.
    Text {
        /// The node's data.
        text: String,
    },
}

/// An element of an inspected page.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InspectedElement {
    /// Lowercase local name.
    pub tag: String,
    /// Attributes by name (sorted, so source order never matters).
    pub attributes: BTreeMap<String, String>,
    /// Requested computed style properties the backend could resolve.
    pub style: BTreeMap<String, String>,
    /// Border box (`getBoundingClientRect` plus scroll offset), when the
    /// element generates a box.
    pub rect: Option<PxRect>,
    /// Child nodes in document order.
    pub children: Vec<InspectedNode>,
}

impl InspectedElement {
    /// The element's `id` attribute, when present and non-empty.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.attributes
            .get("id")
            .map(String::as_str)
            .filter(|id| !id.is_empty())
    }
}

/// Everything one backend reports about a loaded page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageInspection {
    /// The URL the page was loaded from.
    pub url: String,
    /// The request the inspection answered.
    pub request: InspectRequest,
    /// The document element (`<html>`), when the document has one.
    pub root: Option<InspectedElement>,
    /// The semantic page trowser extracts from the same document.
    pub page: SemanticPage,
}

#[cfg(test)]
mod tests {
    use super::{InspectRequest, InspectedElement, InspectedNode, PageInspection, PxRect};

    #[test]
    fn inspections_round_trip_through_json() {
        let mut body = InspectedElement {
            tag: "body".to_string(),
            rect: Some(PxRect {
                x: 0.0,
                y: 8.0,
                width: 1008.0,
                height: 20.5,
            }),
            ..InspectedElement::default()
        };
        body.attributes.insert("id".to_string(), "main".to_string());
        body.style
            .insert("display".to_string(), "block".to_string());
        body.children.push(InspectedNode::Text {
            text: "hi".to_string(),
        });
        let inspection = PageInspection {
            url: "file:///x.html".to_string(),
            request: InspectRequest::default(),
            root: Some(InspectedElement {
                tag: "html".to_string(),
                children: vec![InspectedNode::Element(body)],
                ..InspectedElement::default()
            }),
            page: trowser_render::SemanticPage::default(),
        };
        let json = serde_json::to_string(&inspection).expect("serialize");
        let back: PageInspection = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, inspection);
        let InspectedNode::Element(body) = &back.root.as_ref().unwrap().children[0] else {
            panic!("body element");
        };
        assert_eq!(body.id(), Some("main"));
    }

    #[test]
    fn requests_fill_defaults() {
        let request: InspectRequest =
            serde_json::from_str(r#"{"viewport_width_px": 800}"#).expect("request");
        assert_eq!(request.viewport_width_px, 800);
        assert_eq!(request.viewport_height_px, 768);
        assert!(
            request
                .style_properties
                .iter()
                .any(|name| name == "display")
        );
    }
}
