//! When a page that has loaded is done with the work it scheduled for right after: whether it
//! can be read now, or should run a little longer.
//!
//! The rule needs only what a backend's scheduler says (when the page next has work, and
//! whether the work it just did changed it), so it knows no engine and no clock.

use std::time::Duration;

/// Work due later than this from now is not waited for.
///
/// Rendering that a page puts off until after its load is due at once (React's scheduler) or
/// within a frame or two; a longer look-ahead would also wait for every slow repeating timer.
pub const LOOK_AHEAD: Duration = Duration::from_millis(100);

/// A page whose work changes nothing for this long is done, whatever it still schedules.
const QUIET: Duration = Duration::from_millis(200);

/// The shortest wait between two runs of a page's work, about a frame.
const FRAME: Duration = Duration::from_millis(16);

/// The same for a page that says itself when its next frame is due: no longer than browsers
/// make a chain of timers wait.
const TURN: Duration = Duration::from_millis(4);

/// The most one run of a page's work counts against the bound: a slow `fetch` in it does not
/// use up the time for rendering what it fetched.
const RUN_CHARGE: Duration = Duration::from_millis(50);

/// Time between two looks at a page that waits for its requests.
const LOAD_INTERVAL: Duration = Duration::from_millis(20);

/// What to do next with a page that settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleStep {
    /// Wait this long, run the page's due work, and ask again.
    Wait(Duration),
    /// Read the page: it has settled.
    Settled,
    /// Read the page: its time is up, though it still changes.
    OutOfTime,
}

/// A page on its way to being settled.
#[derive(Debug, Clone)]
pub struct Settling {
    /// What is left of the bound.
    left: Duration,
    /// How long the page has been waited for since it last changed.
    quiet: Duration,
    ran: bool,
    loading: bool,
    /// The shortest wait between two runs.
    gap: Duration,
}

impl Settling {
    /// A page that has just loaded and may take `max_wait` to settle.
    #[must_use]
    pub const fn new(max_wait: Duration) -> Self {
        Self {
            left: max_wait,
            quiet: Duration::ZERO,
            ran: false,
            loading: false,
            gap: FRAME,
        }
    }

    /// A page like that of [`Self::new`] whose work is due exactly when it says so, its animation
    /// frames included: what is due at once need not wait for a frame.
    #[must_use]
    pub const fn in_turns(max_wait: Duration) -> Self {
        Self {
            gap: TURN,
            ..Self::new(max_wait)
        }
    }

    /// The page's due work ran for `took`, and `changed` the page or not.
    pub fn ran(&mut self, took: Duration, changed: bool) {
        self.ran = true;
        self.left = self.left.saturating_sub(took.min(RUN_CHARGE));
        if changed {
            self.quiet = Duration::ZERO;
        }
    }

    /// What to do with a page that waits for its requests, as [`Self::next`] says it for others.
    ///
    /// Their time does not count against the bound (a caller has a limit for all of it), but
    /// making them does, as much as one run can: a page that never stops asking is out of time.
    pub fn next_loading(&mut self, next_wake: Option<Duration>) -> SettleStep {
        if !std::mem::replace(&mut self.loading, true) {
            self.left = self.left.saturating_sub(RUN_CHARGE);
        }
        if self.left.is_zero() {
            return SettleStep::OutOfTime;
        }
        self.quiet = Duration::ZERO;
        SettleStep::Wait(
            next_wake.map_or(LOAD_INTERVAL, |wake| wake.clamp(self.gap, LOAD_INTERVAL)),
        )
    }

    /// What to do with a page whose next work is due in `next_wake` (`None`: it has none).
    pub fn next(&mut self, next_wake: Option<Duration>) -> SettleStep {
        self.loading = false;
        let Some(wake) = next_wake.filter(|wake| *wake <= LOOK_AHEAD) else {
            return SettleStep::Settled;
        };
        if self.quiet >= QUIET {
            return SettleStep::Settled;
        }
        let wait = if self.ran { wake.max(self.gap) } else { wake };
        if self.left.is_zero() || wait > self.left {
            return SettleStep::OutOfTime;
        }
        self.left -= wait;
        self.quiet += wait;
        SettleStep::Wait(wait)
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, FRAME, LOAD_INTERVAL, LOOK_AHEAD, SettleStep, Settling, TURN};

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// Runs a page whose work is always due in `wake`, takes `took` and `changed` the page;
    /// returns the last step and how long was waited.
    fn endless(wake: Duration, took: Duration, changed: bool) -> (SettleStep, Duration) {
        let mut settling = Settling::new(ms(1000));
        let mut waited = Duration::ZERO;
        loop {
            match settling.next(Some(wake)) {
                SettleStep::Wait(wait) => waited += wait,
                step => return (step, waited),
            }
            settling.ran(took, changed);
        }
    }

    #[test]
    fn a_page_with_nothing_due_is_settled_without_a_wait() {
        assert_eq!(Settling::new(ms(1000)).next(None), SettleStep::Settled);
        let later = LOOK_AHEAD + ms(1);
        assert_eq!(
            Settling::new(ms(1000)).next(Some(later)),
            SettleStep::Settled
        );
        assert_eq!(Settling::new(ms(0)).next(None), SettleStep::Settled);
    }

    #[test]
    fn work_due_at_once_runs_at_once_and_then_by_frames() {
        let mut settling = Settling::new(ms(1000));
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(ms(0)));
        settling.ran(ms(3), true);
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(FRAME));
        settling.ran(ms(3), true);
        assert_eq!(settling.next(Some(LOOK_AHEAD)), SettleStep::Wait(ms(100)));
        settling.ran(ms(3), true);
        assert_eq!(settling.next(None), SettleStep::Settled);
    }

    #[test]
    fn a_page_that_says_when_its_frames_are_due_waits_for_no_other() {
        let mut settling = Settling::in_turns(ms(1000));
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(ms(0)));
        settling.ran(ms(3), true);
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(TURN));
        settling.ran(ms(3), true);
        assert_eq!(settling.next(Some(ms(13))), SettleStep::Wait(ms(13)));
        assert_eq!(settling.next_loading(Some(ms(0))), SettleStep::Wait(TURN));
        assert_eq!(settling.next_loading(None), SettleStep::Wait(LOAD_INTERVAL));
    }

    #[test]
    fn a_page_that_never_stops_changing_runs_out_of_time() {
        for wake in [ms(0), ms(50), ms(100)] {
            let (step, waited) = endless(wake, ms(1), true);
            assert_eq!(step, SettleStep::OutOfTime);
            assert!(waited > ms(800) && waited <= ms(1000), "{waited:?}");
        }
        // Even when it leaves no time between two runs.
        assert_eq!(endless(ms(0), ms(500), true).0, SettleStep::OutOfTime);
    }

    #[test]
    fn a_page_that_only_polls_is_settled() {
        let (step, waited) = endless(ms(20), ms(1), false);
        assert_eq!(step, SettleStep::Settled);
        assert_eq!(waited, ms(200));
    }

    #[test]
    fn requests_may_take_longer_than_the_bound() {
        let mut settling = Settling::new(ms(1000));
        for _ in 0..500 {
            assert_eq!(settling.next_loading(None), SettleStep::Wait(LOAD_INTERVAL));
            settling.ran(Duration::ZERO, false);
        }
        // What follows has its time, and is not quiet yet.
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(FRAME));
        settling.ran(ms(1), true);
        assert_eq!(settling.next(None), SettleStep::Settled);
    }

    #[test]
    fn a_page_that_never_stops_asking_runs_out_of_time() {
        let mut settling = Settling::new(ms(1000));
        let mut requests = 0;
        while settling.next_loading(None) != SettleStep::OutOfTime {
            requests += 1;
            settling.ran(ms(1), true);
            if settling.next(Some(ms(0))) == SettleStep::OutOfTime {
                break;
            }
            settling.ran(ms(1), true);
        }
        assert!((5..20).contains(&requests), "{requests}");
    }

    #[test]
    fn a_slow_run_leaves_time_for_what_follows() {
        let mut settling = Settling::new(ms(1000));
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(ms(0)));
        settling.ran(ms(5000), false);
        assert_eq!(settling.next(Some(ms(0))), SettleStep::Wait(FRAME));
    }
}
