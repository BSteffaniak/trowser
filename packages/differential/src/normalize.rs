//! Normalization of inspected DOM trees into comparable element records.
//!
//! Each element gets a stable path: its tag and 1-based `nth-of-type` index
//! among same-tag siblings for every ancestor, plus `#id` where the element
//! has one (`html[1]/body[1]/main[1]#content/p[2]`). Attributes are sorted,
//! trowser's own bookkeeping attributes are dropped, and text follows a
//! [`WhitespacePolicy`].

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use trowser_browser::{InspectedElement, InspectedNode, PxRect};

/// Attribute prefixes that trowser's extractors add to pages; they are never
/// compared.
const IGNORED_ATTRIBUTE_PREFIXES: &[&str] = &["data-trowser-"];

/// Elements whose text keeps its whitespace under
/// [`WhitespacePolicy::Collapse`].
const PREFORMATTED: &[&str] = &["pre", "textarea", "listing", "plaintext", "xmp"];

/// How text nodes are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhitespacePolicy {
    /// Drop whitespace-only text nodes and collapse runs of whitespace to one
    /// space (trimmed), except inside preformatted elements.
    #[default]
    Collapse,
    /// Compare text verbatim.
    Preserve,
}

/// One element of a normalized page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementRecord {
    /// Stable path (see the module docs).
    pub path: String,
    /// Lowercase tag name.
    pub tag: String,
    /// Compared attributes, sorted by name.
    pub attributes: BTreeMap<String, String>,
    /// The element's own text: its text children, normalized and joined.
    pub text: String,
    /// Computed style properties.
    pub style: BTreeMap<String, String>,
    /// Border box in CSS pixels, when the element has one.
    pub rect: Option<PxRect>,
}

/// A normalized page: element records by path, plus a canonical
/// serialization of the DOM.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NormalizedDom {
    /// Records by path, in document order of first appearance.
    pub elements: Vec<ElementRecord>,
    /// Canonical serialization: sorted attributes, normalized text, one
    /// element per line indented by depth.
    pub serialized: String,
}

impl NormalizedDom {
    /// Records keyed by path.
    #[must_use]
    pub fn by_path(&self) -> BTreeMap<&str, &ElementRecord> {
        self.elements
            .iter()
            .map(|record| (record.path.as_str(), record))
            .collect()
    }
}

/// Normalize an inspected document element.
#[must_use]
pub fn normalize(root: Option<&InspectedElement>, policy: WhitespacePolicy) -> NormalizedDom {
    let mut dom = NormalizedDom::default();
    if let Some(root) = root {
        let path = segment(root, 1);
        walk(root, &path, 0, false, policy, &mut dom);
    }
    dom
}

fn segment(element: &InspectedElement, index: usize) -> String {
    let tag = element.tag.to_ascii_lowercase();
    element.id().map_or_else(
        || format!("{tag}[{index}]"),
        |id| format!("{tag}[{index}]#{id}"),
    )
}

fn walk(
    element: &InspectedElement,
    path: &str,
    depth: usize,
    preformatted: bool,
    policy: WhitespacePolicy,
    dom: &mut NormalizedDom,
) {
    let tag = element.tag.to_ascii_lowercase();
    let preformatted = preformatted || PREFORMATTED.contains(&tag.as_str());
    let attributes = element
        .attributes
        .iter()
        .filter(|(name, _)| {
            !IGNORED_ATTRIBUTE_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect::<BTreeMap<_, _>>();

    let texts = text_children(&element.children, preformatted, policy);
    let text = texts.join(" ");

    let indent = "  ".repeat(depth);
    let _ = write!(dom.serialized, "{indent}<{tag}");
    for (name, value) in &attributes {
        let _ = write!(dom.serialized, " {name}=\"{}\"", escape(value));
    }
    dom.serialized.push('>');
    if !text.is_empty() {
        let _ = write!(dom.serialized, " {}", escape(&text));
    }
    dom.serialized.push('\n');

    dom.elements.push(ElementRecord {
        path: path.to_string(),
        tag: tag.clone(),
        attributes,
        text,
        style: element.style.clone(),
        rect: element.rect,
    });

    let mut seen = BTreeMap::<String, usize>::new();
    for child in &element.children {
        if let InspectedNode::Element(child) = child {
            let index = seen.entry(child.tag.to_ascii_lowercase()).or_insert(0);
            *index += 1;
            let child_path = format!("{path}/{}", segment(child, *index));
            walk(child, &child_path, depth + 1, preformatted, policy, dom);
        }
    }
}

/// The element's text children, with adjacent text nodes merged and the
/// whitespace policy applied.
fn text_children(
    children: &[InspectedNode],
    preformatted: bool,
    policy: WhitespacePolicy,
) -> Vec<String> {
    let mut runs = Vec::<String>::new();
    let mut current = String::new();
    let mut in_text = false;
    for child in children {
        match child {
            InspectedNode::Text { text } => {
                current.push_str(text);
                in_text = true;
            }
            InspectedNode::Element(_) => {
                if in_text {
                    runs.push(std::mem::take(&mut current));
                    in_text = false;
                }
            }
        }
    }
    if in_text {
        runs.push(current);
    }
    match policy {
        WhitespacePolicy::Preserve => runs,
        WhitespacePolicy::Collapse => runs
            .into_iter()
            .filter(|run| !run.chars().all(char::is_whitespace))
            .map(|run| {
                if preformatted {
                    run
                } else {
                    collapse_whitespace(&run)
                }
            })
            .collect(),
    }
}

/// Collapse runs of whitespace to one space and trim.
#[must_use]
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("\\n"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use trowser_browser::{InspectedElement, InspectedNode};

    use super::{WhitespacePolicy, normalize};

    fn element(
        tag: &str,
        attributes: &[(&str, &str)],
        children: Vec<InspectedNode>,
    ) -> InspectedNode {
        InspectedNode::Element(InspectedElement {
            tag: tag.to_string(),
            attributes: attributes
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
            children,
            ..InspectedElement::default()
        })
    }

    fn text(text: &str) -> InspectedNode {
        InspectedNode::Text {
            text: text.to_string(),
        }
    }

    fn root(children: Vec<InspectedNode>) -> InspectedElement {
        let InspectedNode::Element(root) = element("HTML", &[], children) else {
            unreachable!()
        };
        root
    }

    #[test]
    fn paths_use_nth_of_type_and_ids() {
        let page = root(vec![element(
            "body",
            &[],
            vec![
                text("\n  "),
                element("p", &[], vec![text("one")]),
                element("div", &[("id", "x")], vec![]),
                element(
                    "p",
                    &[("data-trowser-action-id", "a1")],
                    vec![text(" two \n  lines ")],
                ),
            ],
        )]);
        let dom = normalize(Some(&page), WhitespacePolicy::Collapse);
        let paths = dom
            .elements
            .iter()
            .map(|record| record.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                "html[1]",
                "html[1]/body[1]",
                "html[1]/body[1]/p[1]",
                "html[1]/body[1]/div[1]#x",
                "html[1]/body[1]/p[2]",
            ]
        );
        assert_eq!(dom.elements[4].text, "two lines");
        assert!(dom.elements[4].attributes.is_empty());
        assert_eq!(dom.elements[1].text, "");
        assert!(dom.serialized.contains("  <body>\n    <p> one\n"));
    }

    #[test]
    fn preformatted_text_keeps_its_whitespace() {
        let page = root(vec![element(
            "body",
            &[],
            vec![element("pre", &[], vec![text("a\n  b")])],
        )]);
        let dom = normalize(Some(&page), WhitespacePolicy::Collapse);
        assert_eq!(dom.elements[2].text, "a\n  b");
        let dom = normalize(Some(&page), WhitespacePolicy::Preserve);
        assert_eq!(dom.elements[1].text, "");
    }

    #[test]
    fn adjacent_text_nodes_merge_and_control_characters_are_escaped() {
        let page = root(vec![element(
            "body",
            &[("title", "a\u{1b}[31m")],
            vec![
                text("x"),
                text("y"),
                element("br", &[], vec![]),
                text(" z "),
            ],
        )]);
        let dom = normalize(Some(&page), WhitespacePolicy::Collapse);
        assert_eq!(dom.elements[1].text, "xy z");
        assert!(dom.serialized.contains("title=\"a\\u{1b}[31m\""));
        assert!(!dom.serialized.contains('\u{1b}'));
    }
}
