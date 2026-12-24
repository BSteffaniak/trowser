//! Semantic page extraction over CDP.
//!
//! `extract.js` walks the rendered DOM and returns the page in the exact
//! serde shape of [`SemanticPage`]. This module runs it, falls back to the
//! accessibility tree when the DOM yields nothing, and attaches image
//! previews captured from the page.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use trowser_render::{
    Block, BlockId, BlockKind, BlockLayout, Control, ControlKind, Image, ImagePreview, Link,
    SemanticPage, SemanticRegion, SemanticViewport, TextRun, sanitize_page,
};

use super::{
    CdpConnection, CdpError, CdpResult, base64_decode, is_transient_runtime_evaluate_error,
    runtime_exception_message,
};

/// The DOM walk injected into pages.
const EXTRACTION_JS: &str = include_str!("extract.js");

/// Previews captured per extraction; the rest wait for a later one.
const MAX_NEW_PREVIEWS: usize = 6;
/// Previews kept per tab, by image URL and size.
const MAX_CACHED_PREVIEWS: usize = 96;
/// Largest preview captured, in CSS pixels.
const MAX_PREVIEW_WIDTH: f64 = 900.0;
const MAX_PREVIEW_HEIGHT: f64 = 700.0;

/// Captured image previews of one tab, so scroll syncs and re-extractions do
/// not capture the same image again.
#[derive(Debug, Default)]
pub struct PreviewCache {
    entries: BTreeMap<String, ImagePreview>,
    order: Vec<String>,
}

impl PreviewCache {
    fn get(&self, key: &str) -> Option<&ImagePreview> {
        self.entries.get(key)
    }

    fn insert(&mut self, key: String, preview: ImagePreview) {
        if self.entries.insert(key.clone(), preview).is_none() {
            self.order.push(key);
        }
        while self.order.len() > MAX_CACHED_PREVIEWS {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }
}

#[derive(Debug, Deserialize)]
struct ExtractedDom {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    blocks: Vec<Block>,
    #[serde(default)]
    scroll_y_px: u32,
}

impl CdpConnection {
    pub(super) async fn extract_semantic_page(
        &mut self,
        viewport: Option<SemanticViewport>,
        previews: &mut PreviewCache,
    ) -> CdpResult<SemanticPage> {
        let mut page = self.extract_dom_page().await?;
        if page.blocks.is_empty()
            && let Ok(blocks) = self.extract_accessibility_blocks().await
        {
            page.blocks = blocks;
        }
        if page.blocks.is_empty() {
            page.blocks.push(Block::new(
                BlockId(0),
                BlockKind::paragraph("No text content was found on this page."),
            ));
        }
        page.viewport = viewport;
        self.attach_previews(&mut page, previews).await;
        Ok(sanitize_page(&page))
    }

    async fn extract_dom_page(&mut self) -> CdpResult<SemanticPage> {
        let mut last_error = None;
        for delay in [0_u64, 100, 250, 500] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            match self.try_extract_dom_page().await {
                Ok(page) => return Ok(page),
                Err(error) if is_transient_runtime_evaluate_error(&error) => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or(CdpError::MissingField("Runtime.evaluate.result.value")))
    }

    async fn try_extract_dom_page(&mut self) -> CdpResult<SemanticPage> {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": EXTRACTION_JS,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(message) = runtime_exception_message(&result) {
            return Err(CdpError::Extraction(message));
        }
        let page_json = result
            .get("result")
            .and_then(|value| value.get("value"))
            .and_then(Value::as_str)
            .ok_or(CdpError::MissingField("Runtime.evaluate.result.value"))?;
        let dom: ExtractedDom = serde_json::from_str(page_json)?;
        Ok(SemanticPage {
            url: dom.url,
            title: dom.title,
            blocks: dom.blocks,
            scroll_y_px: dom.scroll_y_px,
            ..SemanticPage::default()
        })
    }

    /// Attach previews to images and media: cached ones always, new ones up
    /// to a budget per extraction, nearest to the current scroll position first.
    async fn attach_previews(&mut self, page: &mut SemanticPage, cache: &mut PreviewCache) {
        let scroll_y = f64::from(page.scroll_y_px);
        let mut wanted = Vec::new();
        for (index, block) in page.blocks.iter_mut().enumerate() {
            let Some(layout) = block.layout.filter(|layout| layout.is_non_empty()) else {
                continue;
            };
            let Some((key, slot)) = preview_slot(&mut block.kind, layout) else {
                continue;
            };
            if let Some(preview) = cache.get(&key) {
                *slot = Some(preview.clone());
            } else {
                wanted.push(((layout.y - scroll_y).abs(), index, key, layout));
            }
        }
        wanted.sort_by(|left, right| left.0.total_cmp(&right.0));
        for (_, index, key, layout) in wanted.into_iter().take(MAX_NEW_PREVIEWS) {
            let Ok(preview) = self.capture_preview(layout).await else {
                continue;
            };
            cache.insert(key, preview.clone());
            if let Some(block) = page.blocks.get_mut(index)
                && let Some((_, slot)) = preview_slot(&mut block.kind, layout)
            {
                *slot = Some(preview);
            }
        }
    }

    async fn capture_preview(&mut self, layout: BlockLayout) -> CdpResult<ImagePreview> {
        let result = self
            .call(
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "fromSurface": true,
                    "captureBeyondViewport": true,
                    "clip": {
                        "x": layout.x.max(0.0),
                        "y": layout.y.max(0.0),
                        "width": layout.width.clamp(1.0, MAX_PREVIEW_WIDTH),
                        "height": layout.height.clamp(1.0, MAX_PREVIEW_HEIGHT),
                        "scale": 1,
                    },
                }),
            )
            .await?;
        let encoded = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or(CdpError::MissingField("Page.captureScreenshot.data"))?;
        let data = base64_decode(encoded.as_bytes())
            .ok_or_else(|| CdpError::Extraction("invalid screenshot base64".to_string()))?;
        let mut preview = ImagePreview {
            mime_type: "image/png".to_string(),
            data,
            width: None,
            height: None,
        };
        let (width, height) = preview.intrinsic_dimensions().ok_or_else(|| {
            CdpError::Extraction("captured screenshot has invalid PNG dimensions".to_string())
        })?;
        preview.width = Some(width);
        preview.height = Some(height);
        Ok(preview)
    }

    async fn extract_accessibility_blocks(&mut self) -> CdpResult<Vec<Block>> {
        let result = self.call("Accessibility.getFullAXTree", json!({})).await?;
        let nodes = result
            .get("nodes")
            .cloned()
            .ok_or(CdpError::MissingField("Accessibility.getFullAXTree.nodes"))?;
        let nodes = serde_json::from_value::<Vec<AxNode>>(nodes)?;
        Ok(ax_blocks(&nodes))
    }
}

/// The cache key and preview slot of a block that shows pixels.
fn preview_slot(
    kind: &mut BlockKind,
    layout: BlockLayout,
) -> Option<(String, &mut Option<ImagePreview>)> {
    let size = format!("{:.0}x{:.0}", layout.width, layout.height);
    match kind {
        BlockKind::Image(image) if !image.url.is_empty() => {
            Some((format!("{size} {}", image.url), &mut image.preview))
        }
        BlockKind::Media(media) if !media.poster_url.is_empty() || !media.source_url.is_empty() => {
            let url = if media.poster_url.is_empty() {
                media.source_url.clone()
            } else {
                media.poster_url.clone()
            };
            Some((format!("{size} {url}"), &mut media.preview))
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct AxNode {
    #[serde(rename = "nodeId")]
    node_id: String,
    #[serde(default)]
    ignored: bool,
    role: Option<AxValue>,
    name: Option<AxValue>,
    value: Option<AxValue>,
    #[serde(default)]
    properties: Vec<AxProperty>,
    #[serde(default, rename = "childIds")]
    child_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct AxProperty {
    name: String,
    value: Option<AxValue>,
}

#[derive(Debug, Deserialize)]
struct AxValue {
    value: Option<Value>,
}

impl AxValue {
    fn string(&self) -> Option<String> {
        self.value.as_ref().and_then(|value| match value {
            Value::String(value) => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            Value::Bool(value) => Some(value.to_string()),
            _ => None,
        })
    }
}

impl AxNode {
    fn role(&self) -> String {
        self.role
            .as_ref()
            .and_then(AxValue::string)
            .unwrap_or_default()
            .to_lowercase()
    }

    fn name(&self) -> String {
        self.name
            .as_ref()
            .and_then(AxValue::string)
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn property(&self, name: &str) -> Option<&AxValue> {
        self.properties
            .iter()
            .find(|property| property.name == name)
            .and_then(|property| property.value.as_ref())
    }
}

/// Blocks from the accessibility tree, for pages whose DOM walk found nothing
/// (closed shadow roots, canvas apps with accessible overlays).
fn ax_blocks(nodes: &[AxNode]) -> Vec<Block> {
    let by_id = nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect::<BTreeMap<_, _>>();
    let children = nodes
        .iter()
        .flat_map(|node| node.child_ids.iter().map(String::as_str))
        .collect::<BTreeSet<_>>();
    let mut blocks = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack = nodes
        .iter()
        .filter(|node| !children.contains(node.node_id.as_str()))
        .rev()
        .map(|node| (node, SemanticRegion::Unknown))
        .collect::<Vec<_>>();
    while let Some((node, inherited)) = stack.pop() {
        if !seen.insert(node.node_id.as_str()) || node.ignored {
            continue;
        }
        let role = node.role();
        let region = ax_region(&role).unwrap_or(inherited);
        if let Some(kind) = ax_kind(node, &role) {
            let id = BlockId(u32::try_from(blocks.len() + 1).unwrap_or(u32::MAX));
            blocks.push(Block::new(id, kind).in_region(region));
        }
        for child in node.child_ids.iter().rev() {
            if let Some(child) = by_id.get(child.as_str()) {
                stack.push((child, region));
            }
        }
    }
    blocks
}

fn ax_region(role: &str) -> Option<SemanticRegion> {
    match role {
        "navigation" => Some(SemanticRegion::Navigation),
        "banner" => Some(SemanticRegion::Header),
        "contentinfo" => Some(SemanticRegion::Footer),
        "complementary" => Some(SemanticRegion::Aside),
        "main" | "article" => Some(SemanticRegion::Main),
        _ => None,
    }
}

fn ax_kind(node: &AxNode, role: &str) -> Option<BlockKind> {
    let name = node.name();
    if name.is_empty() {
        return None;
    }
    let url = || {
        node.property("url")
            .and_then(AxValue::string)
            .unwrap_or_default()
    };
    let checked = || {
        node.property("checked")
            .and_then(AxValue::string)
            .map(|value| value == "true")
    };
    let control = |kind| {
        BlockKind::Control(Control {
            kind,
            label: name.clone(),
            value: node
                .value
                .as_ref()
                .and_then(AxValue::string)
                .unwrap_or_default(),
            checked: checked(),
            ..Control::default()
        })
    };
    Some(match role {
        "heading" => BlockKind::Heading {
            level: node
                .property("level")
                .and_then(AxValue::string)
                .and_then(|level| level.parse().ok())
                .unwrap_or(2),
            runs: vec![TextRun::plain(name)],
        },
        "link" => BlockKind::Paragraph {
            runs: vec![TextRun {
                text: name,
                link: Some(Link {
                    url: url(),
                    action_id: None,
                }),
                ..TextRun::default()
            }],
        },
        "image" | "img" => BlockKind::Image(Image {
            alt: name,
            url: url(),
            ..Image::default()
        }),
        "button" | "menuitem" | "tab" => control(ControlKind::Button),
        "checkbox" | "switch" => control(ControlKind::Checkbox),
        "radio" => control(ControlKind::Radio),
        "textbox" | "searchbox" => control(ControlKind::TextInput),
        "combobox" | "listbox" => control(ControlKind::Select),
        "paragraph" | "statictext" => BlockKind::paragraph(name),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use trowser_render::{BlockKind, Container, ControlKind, SemanticPage, TextStyle};

    use super::{AxNode, ExtractedDom, ax_blocks};

    /// The script's output shape must deserialize into the model.
    #[test]
    fn extraction_output_matches_the_model() {
        let json = r#"{
            "url": "https://example.com/",
            "title": "Example",
            "scroll_y_px": 12,
            "blocks": [
                {"id": 1, "kind": {"Heading": {"level": 1, "runs": [{"text": "Hi", "style": 0, "link": null}]}},
                 "region": "Main", "containers": [], "layout": {"x": 0, "y": 10, "width": 100, "height": 20}},
                {"id": 2, "kind": {"Paragraph": {"runs": [
                    {"text": "bold ", "style": 1, "link": null},
                    {"text": "link", "style": 0, "link": {"url": "https://e/", "action_id": "a-1"}}]}},
                 "region": "Unknown", "containers": [{"ListItem": {"item": 7, "marker": "1."}}, "Quote"], "layout": null},
                {"id": 3, "kind": "Rule", "region": "Footer", "containers": ["Indent"], "layout": null},
                {"id": 4, "kind": {"Control": {"action_id": "a-2", "kind": "Checkbox", "label": "Agree",
                    "value": "", "placeholder": "", "checked": true, "options": [], "disabled": false}},
                 "region": "Main", "containers": [], "layout": null},
                {"id": 5, "kind": {"Table": {"caption": [], "rows": [{"header": true, "cells": [
                    {"runs": [{"text": "A", "style": 0, "link": null}], "header": true, "colspan": 1, "numeric": false}]}]}},
                 "region": "Main", "containers": [], "layout": null},
                {"id": 6, "kind": {"Disclosure": {"runs": [{"text": "More", "style": 0, "link": null}], "open": false, "action_id": "a-3"}},
                 "region": "Main", "containers": [], "layout": null}
            ]
        }"#;
        let dom: ExtractedDom = serde_json::from_str(json).unwrap();
        assert_eq!(dom.blocks.len(), 6);
        assert_eq!(dom.scroll_y_px, 12);
        let BlockKind::Paragraph { runs } = &dom.blocks[1].kind else {
            panic!("paragraph expected");
        };
        assert_eq!(runs[0].style, TextStyle::STRONG);
        assert_eq!(runs[1].link.as_ref().unwrap().url, "https://e/");
        assert_eq!(dom.blocks[1].containers[1], Container::Quote);
        let BlockKind::Control(control) = &dom.blocks[3].kind else {
            panic!("control expected");
        };
        assert_eq!(control.kind, ControlKind::Checkbox);
        let page = SemanticPage {
            blocks: dom.blocks,
            ..SemanticPage::default()
        };
        assert_eq!(page.links().len(), 1);
    }

    #[test]
    fn accessibility_fallback_keeps_landmarks_and_order() {
        let nodes: Vec<AxNode> = serde_json::from_str(
            r#"[
                {"nodeId": "1", "role": {"value": "RootWebArea"}, "name": {"value": "Doc"}, "childIds": ["2", "4"]},
                {"nodeId": "2", "role": {"value": "navigation"}, "childIds": ["3"]},
                {"nodeId": "3", "role": {"value": "link"}, "name": {"value": "Home"},
                 "properties": [{"name": "url", "value": {"value": "https://e/"}}]},
                {"nodeId": "4", "role": {"value": "heading"}, "name": {"value": "Title"},
                 "properties": [{"name": "level", "value": {"value": 1}}]}
            ]"#,
        )
        .unwrap();
        let blocks = ax_blocks(&nodes);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].region, trowser_render::SemanticRegion::Navigation);
        assert!(matches!(
            blocks[1].kind,
            BlockKind::Heading { level: 1, .. }
        ));
    }
}
