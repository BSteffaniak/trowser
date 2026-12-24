//! Settling: letting a page that has loaded do the work it put off until after its load, for a
//! client that reads it once (`trowser open --non-interactive`, `trowser print`).
//!
//! Outside visual mode nothing ticks a native tab, so a page rendered from a timer (React
//! renders from one) would be read before it renders. [`Settling`] says how long to go on.
//!
//! Navigations its timers ask for are not followed: they wait for the tab's next visual
//! request, as a background tab's do.

use std::time::{Duration, Instant};

use tokio::sync::{broadcast, oneshot};
use trowser_browser::settle::{SettleStep, Settling};
use trowser_ipc::{Response, SettleState};
use trowser_session_models::TabId;

use crate::{TabEngine, TabError, TabResult, TrowserServer, run_blocking};

/// The longest a page is given in all, slow script turns and fetches included.
const SETTLE_LIMIT: Duration = Duration::from_secs(10);

/// Tells whoever waits for a tab that it closes.
#[derive(Debug, Clone)]
pub struct Closing(broadcast::Sender<TabId>);

impl Default for Closing {
    fn default() -> Self {
        Self(broadcast::Sender::new(64))
    }
}

impl Closing {
    /// `tab` closes now.
    pub fn announce(&self, tab: &TabId) {
        // (Nobody has to be waiting.)
        let _ = self.0.send(tab.clone());
    }
}

impl TrowserServer {
    pub(crate) async fn handle_settle(&self, tab: Option<TabId>, max_wait_ms: u32) -> Response {
        let started = Instant::now();
        // (Before the look at the tab, so no closing goes unnoticed.)
        let closing = self.closing.0.subscribe();
        let active = match tab {
            Some(tab) => Some(tab),
            None => self.active_tab_id().await,
        };
        let result = match active {
            Some(tab) => {
                let max_wait = Duration::from_millis(u64::from(max_wait_ms)).min(SETTLE_LIMIT);
                tokio::select! {
                    settled = tokio::time::timeout(SETTLE_LIMIT, self.settle(&tab, max_wait)) => {
                        settled.unwrap_or(Ok(SettleState::Running))
                    }
                    () = self.closed(closing, &tab) => Err(TabError::Other(format!(
                        "tab {} was closed while its page settled",
                        tab.as_str()
                    ))),
                    () = self.lifecycle.stopped() => {
                        Err(TabError::Other("the daemon is stopping".to_string()))
                    }
                }
            }
            // Whoever reads the page says what is missing.
            None => Ok(SettleState::Unsupported),
        };
        match result {
            Ok(state) => Response::Settled {
                state,
                waited_ms: u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX),
            },
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    /// Runs `tab`'s work as it becomes due until its page has settled.
    async fn settle(&self, tab: &TabId, max_wait: Duration) -> TabResult<SettleState> {
        let engine = self.state.lock().await.tabs.get(tab).map(|tab| tab.engine);
        match engine {
            None => {
                return Err(TabError::Other(format!("unknown tab {}", tab.as_str())));
            }
            Some(TabEngine::Cdp) => return Ok(SettleState::Unsupported),
            Some(TabEngine::Native) => {}
        }
        let native = self.native_awake(tab, None).await?;
        // Asked before the first tick: a page with nothing due (no scripts, or scripts that
        // were stopped at a bound) is never ticked.
        let mut next_wake = {
            let tab = tab.clone();
            run_blocking(move || native.next_wake(&tab)).await?
        };
        let mut settling = Settling::new(max_wait);
        loop {
            match settling.next(next_wake) {
                SettleStep::Settled => return Ok(SettleState::Settled),
                SettleStep::OutOfTime => return Ok(SettleState::Running),
                SettleStep::Wait(wait) => tokio::time::sleep(wait).await,
            }
            let ran = Instant::now();
            let tick = self.tick_to_its_end(tab).await?;
            settling.ran(ran.elapsed(), tick.changed);
            next_wake = tick.next_wake;
        }
    }

    /// Ticks `tab` in a task of its own: what the page did is recorded even when the settling
    /// that asked for it is over before the page's turn is.
    async fn tick_to_its_end(&self, tab: &TabId) -> TabResult<crate::visual::Tick> {
        let (done, ticked) = oneshot::channel();
        let (server, tab) = (self.clone(), tab.clone());
        self.lifecycle.spawn(async move {
            let _ = done.send(server.tick(&tab).await);
        });
        ticked
            .await
            .unwrap_or_else(|_| Err(TabError::Other("the daemon is stopping".to_string())))
    }

    /// Waits until `tab` closes.
    async fn closed(&self, mut closing: broadcast::Receiver<TabId>, tab: &TabId) {
        loop {
            match closing.recv().await {
                Ok(closed) if closed == *tab => return,
                Ok(_) => {}
                // Too many closings to keep: the tab may be among those that were lost.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !self.state.lock().await.tabs.contains_key(tab) {
                        return;
                    }
                }
                // (The sender lives as long as `self`.)
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
    }
}
