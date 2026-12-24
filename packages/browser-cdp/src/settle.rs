//! Letting a page that has loaded do the work it put off until after its load, by the rule of
//! [`trowser_browser::settle`].
//!
//! Chromium runs a page's timers by itself and does not say when the next one is due. It does
//! say for how long the page's scripts have run (`ScriptDuration`, which our own evaluations do
//! not count towards; about 1 ms to ask). So instead of asking whether work is due within
//! [`LOOK_AHEAD`], a page is watched for that long: if none of its scripts ran, none was. A
//! page that never ran a script is not waited for at all.
//!
//! A page waits for its requests, too. As on the native engine, whose turns include their
//! fetches, that time does not count against the bound, only against a limit for all of it.
//!
//! Chromium slows the timers of a tab down, and stops its frames, once another tab is in front:
//! a second one opened meanwhile would make the first look settled. So a tab is told that it is
//! in front (focus emulation) for as long as it settles.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;
use trowser_browser::settle::{LOOK_AHEAD, SettleStep, Settling};
use trowser_render::SemanticPage;
use trowser_session_models::TabId;

use super::{CdpBrowser, CdpConnection, CdpError, CdpPage, CdpResult};

/// Time between two looks at a page.
const LOOK_INTERVAL: Duration = Duration::from_millis(20);

/// How long a page may take to answer a look. One that takes longer is busy, which is an answer
/// as well; other tabs wait meanwhile.
const LOOK_TIMEOUT: Duration = Duration::from_millis(250);

/// Least time between two reads of a page that waits for its requests.
const READ_INTERVAL: Duration = Duration::from_millis(500);

/// Notes in a world of its own, which the page cannot see, whether the document changes.
const WATCH_JS: &str = "(() => {
  globalThis.watcher?.disconnect();
  globalThis.changed = false;
  const watch = (root) => {
    watcher.observe(root, { subtree: true, childList: true, attributes: true, characterData: true });
    for (const element of root.querySelectorAll('*')) {
      if (element.shadowRoot) watch(element.shadowRoot);
    }
  };
  globalThis.watcher = new MutationObserver((records) => {
    globalThis.changed = true;
    for (const { addedNodes } of records) {
      for (const node of addedNodes) {
        if (node.shadowRoot) watch(node.shadowRoot);
        if (node.querySelectorAll) {
          for (const element of node.querySelectorAll('*')) {
            if (element.shadowRoot) watch(element.shadowRoot);
          }
        }
      }
    }
  });
  watch(document);
})()";

/// Whether the document changed since the last time this was asked.
const CHANGED_JS: &str = "(() => { const was = changed; changed = false; return was; })()";

/// What the scripts of a page had run when it was read, and when that was.
#[derive(Debug, Clone, Copy)]
pub struct Mark {
    script_duration: f64,
    at: Instant,
}

/// The requests a page waits for.
#[derive(Debug, Default)]
pub struct Requests {
    in_flight: BTreeSet<String>,
    /// How many there have been.
    started: u64,
}

impl Requests {
    /// Takes note of the event `method` with `params`.
    pub fn note(&mut self, method: &str, params: &Value) {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return;
        };
        match method {
            // (What the page shows can depend on these. Not on a beacon, nor on an event
            // stream, which never ends.)
            "Network.requestWillBeSent"
                if matches!(
                    params.get("type").and_then(Value::as_str),
                    Some("Document" | "Script" | "Fetch" | "XHR")
                ) =>
            {
                if self.in_flight.insert(id.to_string()) {
                    self.started += 1;
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                self.in_flight.remove(id);
            }
            _ => {}
        }
    }

    /// The page is left for another one.
    pub fn clear(&mut self) {
        self.in_flight.clear();
    }
}

/// A tab on its way to being settled. Its browser is free between two looks at it.
#[derive(Debug)]
pub struct TabSettling {
    rule: Settling,
    /// When the wait is over in any case.
    deadline: Instant,
    /// The page was told that it is in front.
    in_front: bool,
    /// Since when none of the page's scripts ran.
    idle_since: Instant,
    script_duration: f64,
    requests_started: u64,
    /// The world of [`WATCH_JS`], once it watches.
    world: Option<i64>,
    /// The page did something since it was read.
    ran: bool,
    /// When the page last did something that was not read yet, also not by
    /// [`CdpBrowser::read_waiting`].
    unread_since: Option<Instant>,
    read_at: Instant,
    /// A script kept the page from answering the last look.
    busy: bool,
}

/// What a look at a page saw.
struct Look {
    script_duration: f64,
    /// Whether the document changed since the last look.
    changed: bool,
}

impl CdpBrowser {
    /// Begins to settle `tab_id`, for about `max_wait` at most plus the time it waits for
    /// requests, and for `limit` in all; ends with [`Self::read_settled`]. `None`: the browser has no page for it, or cannot tell.
    #[must_use]
    pub fn settling(
        &self,
        tab_id: &TabId,
        max_wait: Duration,
        limit: Duration,
    ) -> Option<TabSettling> {
        let page = self.pages.get(tab_id)?;
        let mark = page.mark?;
        Some(TabSettling {
            rule: Settling::new(max_wait),
            deadline: Instant::now() + limit,
            in_front: false,
            idle_since: mark.at,
            script_duration: mark.script_duration,
            requests_started: page.cdp.requests.started,
            world: None,
            ran: false,
            read_at: mark.at,
            unread_since: None,
            busy: false,
        })
    }

    /// Looks at `tab_id` and says how to go on: look again after a wait, or read the page.
    ///
    /// # Errors
    ///
    /// * The tab is gone, or its browser.
    pub async fn settle_step(
        &mut self,
        tab_id: &TabId,
        settling: &mut TabSettling,
    ) -> CdpResult<SettleStep> {
        self.page_mut(tab_id)?.settle_step(settling).await
    }

    /// The content of `tab_id` as it is now, if `settling` waits only for requests of the page,
    /// which may take long, and the page did something since it was read.
    ///
    /// # Errors
    ///
    /// * The tab is gone, or it cannot be read.
    pub async fn read_waiting(
        &mut self,
        tab_id: &TabId,
        settling: &mut TabSettling,
    ) -> CdpResult<Option<SemanticPage>> {
        let page = self.page_mut(tab_id)?;
        let rests = (settling.unread_since).is_some_and(|since| since.elapsed() >= LOOK_AHEAD)
            && settling.read_at.elapsed() >= READ_INTERVAL;
        if !rests || settling.busy || page.cdp.requests.in_flight.is_empty() {
            return Ok(None);
        }
        settling.unread_since = None;
        settling.read_at = Instant::now();
        let content = page.extract().await?;
        // (Reading marks the elements that can be acted on: not a change of the page's own.)
        if let Some(world) = settling.world {
            match page.cdp.evaluate_in(world, CHANGED_JS).await {
                Ok(_) | Err(CdpError::Method { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Some(content))
    }

    /// The content of `tab_id` as it is now, if `settling` saw the page do anything since it
    /// was last read (`None`, too, for one that is too busy to be read).
    ///
    /// # Errors
    ///
    /// * The tab is gone, or it cannot be read.
    pub async fn read_settled(
        &mut self,
        tab_id: &TabId,
        settling: TabSettling,
    ) -> CdpResult<Option<SemanticPage>> {
        let page = self.page_mut(tab_id)?;
        if settling.in_front {
            page.in_front = page.in_front.saturating_sub(1);
            if page.in_front == 0 {
                page.set_in_front(false).await?;
            }
        }
        if !settling.ran || settling.busy {
            return Ok(None);
        }
        page.extract().await.map(Some)
    }
}

impl CdpPage {
    async fn settle_step(&mut self, settling: &mut TabSettling) -> CdpResult<SettleStep> {
        let started = Instant::now();
        let look = tokio::time::timeout(LOOK_TIMEOUT, self.look(settling)).await;
        // (`None`: a script keeps the page from answering.)
        let look = look.ok().transpose()?;
        settling.busy = look.is_none();
        let requests = &self.cdp.requests;
        let waits = !requests.in_flight.is_empty();
        let asked = requests.started != settling.requests_started;
        settling.requests_started = requests.started;
        #[allow(clippy::float_cmp, reason = "the same number again: nothing ran")]
        let ran = look
            .as_ref()
            .is_none_or(|look| look.script_duration != settling.script_duration);
        let changed = look.as_ref().is_none_or(|look| look.changed);
        if let Some(look) = &look {
            settling.script_duration = look.script_duration;
            if look.script_duration == 0.0 && !waits {
                return Ok(SettleStep::Settled);
            }
        }
        if ran || changed || waits || asked {
            settling.ran = true;
            settling.idle_since = Instant::now();
        }
        if ran || changed || asked {
            settling.unread_since = Some(Instant::now());
        }
        if started >= settling.deadline {
            return Ok(SettleStep::OutOfTime);
        }
        if ran || changed || asked {
            // A request counts like a turn that makes one: as much as one turn can.
            let took = if asked {
                LOOK_TIMEOUT
            } else {
                started.elapsed()
            };
            settling.rule.ran(took, changed || waits);
        } else if waits {
            return Ok(SettleStep::Wait(LOOK_INTERVAL));
        }
        let left = LOOK_AHEAD.saturating_sub(settling.idle_since.elapsed());
        let next = (!left.is_zero()).then(|| left.min(LOOK_INTERVAL));
        Ok(settling.rule.next(next))
    }

    async fn look(&mut self, settling: &mut TabSettling) -> CdpResult<Look> {
        let script_duration = self.cdp.script_duration().await?;
        if script_duration == 0.0 {
            return Ok(Look {
                script_duration,
                changed: false,
            });
        }
        if !settling.in_front {
            settling.in_front = true;
            self.in_front += 1;
            self.set_in_front(true).await?;
        }
        let changed = match settling.world {
            // (What changed before this shows in what ran before it.)
            None => false,
            Some(world) => match self.cdp.evaluate_in(world, CHANGED_JS).await {
                Ok(changed) => changed.as_bool().unwrap_or(false),
                // The page went to another one, and its worlds with it.
                Err(CdpError::Method { .. }) => {
                    settling.world = None;
                    true
                }
                Err(error) => return Err(error),
            },
        };
        if settling.world.is_none() {
            match self.watch().await {
                Ok(world) => settling.world = Some(world),
                // (Between two pages: with the next look.)
                Err(CdpError::Method { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Look {
            script_duration,
            changed,
        })
    }

    /// Tells the page whether it is in front, whatever tab is. (Without waiting for an answer:
    /// a busy page has none.)
    async fn set_in_front(&mut self, in_front: bool) -> CdpResult<()> {
        self.cdp
            .send(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": in_front }),
            )
            .await
            .map(drop)
    }

    /// Begins to watch the document for changes; returns the world that does.
    async fn watch(&mut self) -> CdpResult<i64> {
        let tree = self.cdp.call("Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or(CdpError::MissingField("Page.getFrameTree.frame.id"))?;
        // (A world for each: two that settle the tab at once would take changes from each other.)
        self.worlds += 1;
        let name = format!("trowser-settle-{}", self.worlds);
        let world = self
            .cdp
            .call(
                "Page.createIsolatedWorld",
                json!({ "frameId": frame, "worldName": name }),
            )
            .await?
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or(CdpError::MissingField("executionContextId"))?;
        self.cdp.evaluate_in(world, WATCH_JS).await?;
        Ok(world)
    }

    /// Reads the page, and remembers what it had done by then.
    pub(super) async fn extract(&mut self) -> CdpResult<SemanticPage> {
        // (Before the page is read: what it does from now on may be missing.)
        self.mark = match self.cdp.script_duration().await {
            Ok(script_duration) => Some(Mark {
                script_duration,
                at: Instant::now(),
            }),
            // This Chromium does not tell.
            Err(CdpError::Method { .. } | CdpError::MissingField(_)) => None,
            // (Too busy to answer: reading it would only wait as long again.)
            Err(error) => return Err(error),
        };
        self.cdp
            .extract_semantic_page(self.viewport, &mut self.previews)
            .await
    }
}

impl CdpConnection {
    /// For how long the page's scripts have run, in seconds.
    async fn script_duration(&mut self) -> CdpResult<f64> {
        let metrics = self.call("Performance.getMetrics", json!({})).await?;
        metrics
            .get("metrics")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|metric| {
                metric
                    .get("name")
                    .is_some_and(|name| name == "ScriptDuration")
            })
            .and_then(|metric| metric.get("value"))
            .and_then(Value::as_f64)
            .ok_or(CdpError::MissingField("ScriptDuration"))
    }

    async fn evaluate_in(&mut self, world: i64, expression: &str) -> CdpResult<Value> {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expression, "contextId": world, "returnByValue": true }),
            )
            .await?;
        Ok(result.pointer("/result/value").cloned().unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Requests;

    #[test]
    fn only_requests_a_page_may_render_from_are_waited_for() {
        let mut requests = Requests::default();
        for (id, kind) in [
            ("1", "Fetch"),
            ("2", "Image"),
            ("3", "EventSource"),
            ("4", "Ping"),
            ("5", "Script"),
            ("5", "Script"),
        ] {
            let params = json!({ "requestId": id, "type": kind });
            requests.note("Network.requestWillBeSent", &params);
        }
        assert_eq!(requests.started, 2, "a redirect is the same request");
        requests.note("Network.responseReceived", &json!({ "requestId": "1" }));
        assert_eq!(requests.in_flight.len(), 2);
        requests.note("Network.loadingFinished", &json!({ "requestId": "1" }));
        requests.note("Network.loadingFailed", &json!({ "requestId": "5" }));
        assert!(requests.in_flight.is_empty());
    }
}
