//! Page inspection over `CDP`: Chromium as the oracle for differential
//! testing.

use std::time::Duration;

use serde_json::{Value, json};
use trowser_browser::{InspectRequest, InspectedElement, PageInspection};
use trowser_render::SemanticViewport;
use trowser_session_models::TabId;

use crate::{CdpBrowser, CdpError, CdpPage, CdpResult, runtime_exception_message};

const INSPECTION_JS: &str = include_str!("inspect.js");

impl CdpBrowser {
    /// Loads `url` in `tab_id` (replacing any page it had) at the request's
    /// viewport, lets timers run for `settle_ms` after the load event, and
    /// reports the page's DOM, computed styles, border boxes and semantic
    /// page.
    ///
    /// The DOM is inspected before semantic extraction, so extraction's own
    /// bookkeeping attributes never appear in it.
    ///
    /// # Errors
    ///
    /// Returns an error if target creation, navigation, evaluation or
    /// extraction fails, or the inspection has an unexpected shape.
    pub async fn inspect_tab(
        &mut self,
        tab_id: TabId,
        url: &str,
        request: &InspectRequest,
    ) -> CdpResult<PageInspection> {
        if self.pages.contains_key(&tab_id) {
            self.close_tab(&tab_id).await?;
        }
        let mut page =
            CdpPage::create(self.port, &self.resource_policy, self.sending.clone(), None).await?;
        let viewport = SemanticViewport {
            width_px: request.viewport_width_px,
            height_px: request.viewport_height_px,
        };
        let result = page.inspect(url, viewport, request).await;
        self.pages.insert(tab_id, page);
        result
    }
}

impl CdpPage {
    async fn inspect(
        &mut self,
        url: &str,
        viewport: SemanticViewport,
        request: &InspectRequest,
    ) -> CdpResult<PageInspection> {
        self.set_viewport(Some(viewport)).await?;
        // Classic scrollbars would take their width from the layout viewport
        // of pages taller than the window; trowser's engines draw none, so
        // every page is compared at the full requested width.
        self.cdp
            .call("Emulation.setScrollbarsHidden", json!({ "hidden": true }))
            .await?;
        self.cdp
            .call("Page.navigate", json!({ "url": url }))
            .await?;
        self.wait_for_page_load(Duration::from_secs(15)).await;
        if request.settle_ms > 0 {
            self.evaluate(&format!(
                "new Promise((resolve) => setTimeout(resolve, {}))",
                request.settle_ms
            ))
            .await?;
        }
        let properties = serde_json::to_string(&request.style_properties)?;
        let root = self
            .evaluate(&format!("({INSPECTION_JS})({properties})"))
            .await?;
        let root = if root.is_null() {
            None
        } else {
            Some(
                serde_json::from_value::<InspectedElement>(root)
                    .map_err(|error| CdpError::Extraction(format!("inspection: {error}")))?,
            )
        };
        let page = self
            .cdp
            .extract_semantic_page(self.viewport, &mut self.previews)
            .await?;
        Ok(PageInspection {
            url: url.to_string(),
            request: request.clone(),
            root,
            page,
        })
    }

    async fn evaluate(&mut self, expression: &str) -> CdpResult<Value> {
        let result = self
            .cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(message) = runtime_exception_message(&result) {
            return Err(CdpError::Extraction(message));
        }
        Ok(result
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::INSPECTION_JS;

    #[test]
    fn inspection_script_is_a_function_expression() {
        let script = INSPECTION_JS.trim();
        assert!(script.contains("(function (properties)"));
        assert!(script.ends_with("})"));
    }
}
