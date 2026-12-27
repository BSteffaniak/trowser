//! Waiting for news: a client that shows a tab leaves a request with the daemon
//! ([`trowser_ipc::Request::VisualWait`]), which answers once another frame is worth asking
//! for, instead of asking for frames again and again.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use trowser_ipc::Response;
use trowser_session_models::TabId;

use super::{MIN_POLL, TICK_LEASE, VisualFocus};
use crate::{ServerState, TabEngine, TrowserServer};

/// The longest a client waits. (It gives up on a request after 30 seconds.)
const WAIT_LIMIT: Duration = Duration::from_secs(20);

/// What clients that wait want to know of the tabs.
#[derive(Debug, Clone, Default)]
pub struct News {
    tabs: BTreeMap<TabId, TabNews>,
    /// Told of every change.
    changes: Arc<Notify>,
}

#[derive(Debug, Clone, Default)]
struct TabNews {
    /// The frames up to this one show less than the tab does.
    outdated: u64,
    /// When the tab's last frame should be followed by another, whatever happens.
    due: Option<Instant>,
}

impl News {
    /// `tab` went away.
    pub fn forget(&mut self, tab: &TabId) {
        self.tabs.remove(tab);
        self.changes.notify_waiters();
    }

    /// The next frame of `tab` is due `after` now, if it is without a change.
    pub(super) fn set_due(&mut self, tab: &TabId, after: Option<Duration>) {
        self.tabs.entry(tab.clone()).or_default().due =
            after.and_then(|after| Instant::now().checked_add(after));
    }
}

impl ServerState {
    /// Begins a frame: its number. (What changes from here on may not be in it.)
    pub(super) const fn begin_frame(&mut self) -> u64 {
        self.next_visual_generation = self.next_visual_generation.saturating_add(1);
        self.next_visual_generation
    }

    /// `tab` changed: the frames taken of it so far are outdated.
    pub fn tab_changed(&mut self, tab: &TabId) {
        self.news.tabs.entry(tab.clone()).or_default().outdated = self.next_visual_generation;
        self.news.changes.notify_waiters();
    }

    /// `tab` changed while `frame` was made of it, which shows the change: the ones before it
    /// are outdated, and `frame` itself if another was begun since. (They work on the page in
    /// turn, and it is unknown whose turn came last.)
    pub(super) fn frame_changed(&mut self, tab: &TabId, frame: u64) {
        if self.next_visual_generation != frame {
            self.tab_changed(tab);
            return;
        }
        let news = self.news.tabs.entry(tab.clone()).or_default();
        news.outdated = news.outdated.max(frame.saturating_sub(1));
        self.news.changes.notify_waiters();
    }

    /// When to answer a client that shows `frame` of `tab` and waits until `end` at most, if
    /// not now.
    fn answer_at(&self, tab: &TabId, frame: u64, end: Instant) -> Option<Instant> {
        let shown = self.active_tab.as_ref() == Some(tab)
            && self.tabs.get(tab).is_some_and(|entry| {
                entry.engine == TabEngine::Native && !entry.lifecycle.is_sleeping()
            });
        let news = self.news.tabs.get(tab)?;
        // (A frame that is still to come is one of another daemon.)
        let current = news.outdated < frame && frame <= self.next_visual_generation;
        (shown && current && !self.visual_pending.contains_key(tab))
            .then(|| news.due.map_or(end, |due| due.min(end)))
    }
}

impl TrowserServer {
    /// Waits until the client that shows `frame` of `tab` should ask for another, `max_wait` at
    /// most, and keeps the tab ticking meanwhile.
    pub(crate) async fn handle_visual_wait(
        &self,
        tab: &TabId,
        frame: u64,
        max_wait: Duration,
    ) -> Response {
        let start = Instant::now();
        let end = start + max_wait.min(WAIT_LIMIT);
        let notify = Arc::clone(&self.state.lock().await.news.changes);
        loop {
            let changed = notify.notified();
            tokio::pin!(changed);
            // (Hears of changes from here on.)
            changed.as_mut().enable();
            let until = {
                let mut state = self.state.lock().await;
                let until = state.answer_at(tab, frame, end);
                if until.is_some() {
                    state.visual_focus = Some(VisualFocus {
                        tab: tab.clone(),
                        lease_until: Instant::now() + TICK_LEASE,
                    });
                }
                until
            };
            let Some(until) = until else { break };
            let now = Instant::now();
            if until <= now {
                break;
            }
            tokio::select! {
                () = changed => {}
                () = tokio::time::sleep_until(until.min(now + TICK_LEASE / 2).into()) => {}
                () = self.lifecycle.stopped() => return Response::Ok,
            }
        }
        // A page that changes all the time is shown as often as one with timers.
        let soonest = (start + MIN_POLL).min(end);
        tokio::time::sleep_until(soonest.into()).await;
        Response::Ok
    }
}
