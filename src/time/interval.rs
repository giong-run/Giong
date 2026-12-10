//! [`Interval`]: a timer that ticks at a fixed period.

use std::fmt;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use super::{after, sleep_until, Instant, Sleep};

/// What an [`Interval`] does when ticks were missed: when a whole period or
/// more passed between a tick's deadline and the call that takes it (the
/// task was busy, or its worker was).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MissedTickBehavior {
    /// Fire every missed tick at once, then go on with the original
    /// schedule. Tokio's default; right when each tick stands for work that
    /// must happen once per period, whenever it runs.
    Burst,
    /// Fire one tick now, and the next a full period after this call: the
    /// schedule moves to now.
    Delay,
    /// Fire one tick now, and the next at the next deadline of the original
    /// schedule that is still ahead: missed ticks are dropped, and the ticks
    /// stay on their grid. The default: a periodic job (a flush, a
    /// heartbeat, a metrics scrape) runs once after a stall, not once per
    /// period it missed.
    #[default]
    Skip,
}

impl MissedTickBehavior {
    fn next(self, deadline: Instant, now: Instant, period: Duration) -> Instant {
        match self {
            MissedTickBehavior::Burst => after(deadline, period),
            MissedTickBehavior::Delay => after(now, period),
            MissedTickBehavior::Skip => {
                let late = now.saturating_duration_since(deadline).as_nanos();
                let period_ns = period.as_nanos();
                let periods = late / period_ns + 1;
                // A deadline that would not fit in an `Instant` is years
                // away: saturate as `sleep` does.
                let ahead = u32::try_from(periods)
                    .ok()
                    .and_then(|n| period.checked_mul(n))
                    .and_then(|d| deadline.checked_add(d));
                ahead.unwrap_or_else(|| after(now, period))
            }
        }
    }
}

/// A timer that ticks every `period`, from [`interval`] or [`interval_at`].
///
/// Each [`tick`](Self::tick) waits for the next deadline of the schedule,
/// so the time the task spends between ticks does not make the schedule
/// drift, as a loop around [`sleep`](super::sleep) would. When ticks were
/// missed, [`MissedTickBehavior`] says what happens; the default skips
/// them. Like [`Sleep`], `Send`.
///
/// ```
/// use std::time::Duration;
/// use giong::time::interval;
///
/// giong::block_on(async {
///     let mut every = interval(Duration::from_millis(10));
///     let start = every.tick().await; // the first tick is at once
///     every.tick().await;
///     every.tick().await;
///     assert!(start.elapsed() >= Duration::from_millis(20));
/// });
/// ```
pub struct Interval {
    sleep: Sleep,
    period: Duration,
    missed: MissedTickBehavior,
}

/// An [`Interval`] whose first tick is at once, then every `period`.
///
/// # Panics
///
/// If `period` is zero.
pub fn interval(period: Duration) -> Interval {
    interval_at(crate::record::now(), period)
}

/// An [`Interval`] whose first tick is at `start`, then every `period`.
///
/// # Panics
///
/// If `period` is zero.
pub fn interval_at(start: Instant, period: Duration) -> Interval {
    assert!(!period.is_zero(), "an interval needs a period above zero");
    Interval {
        sleep: sleep_until(start),
        period,
        missed: MissedTickBehavior::default(),
    }
}

impl Interval {
    /// Waits for the next tick and returns its deadline (when it was due,
    /// not when it fired).
    ///
    /// Cancel safe: a dropped call takes no tick; the next call gets it.
    pub async fn tick(&mut self) -> Instant {
        poll_fn(|cx| self.poll_tick(cx)).await
    }

    /// [`tick`](Self::tick) as a poll function, for hand-written futures.
    pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
        if Pin::new(&mut self.sleep).poll(cx).is_pending() {
            return Poll::Pending;
        }
        let deadline = self.sleep.deadline();
        let now = crate::record::now();
        let next = if now.saturating_duration_since(deadline) >= self.period {
            self.missed.next(deadline, now, self.period)
        } else {
            after(deadline, self.period)
        };
        self.sleep.reset(next);
        Poll::Ready(deadline)
    }

    /// Moves the schedule so that the next tick is a full period from now.
    pub fn reset(&mut self) {
        self.sleep.reset(after(crate::record::now(), self.period));
    }

    /// The time between ticks.
    pub fn period(&self) -> Duration {
        self.period
    }

    /// What happens to missed ticks.
    pub fn missed_tick_behavior(&self) -> MissedTickBehavior {
        self.missed
    }

    /// Changes what happens to missed ticks.
    pub fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
        self.missed = behavior;
    }
}

impl fmt::Debug for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interval")
            .field("next", &self.sleep.deadline())
            .field("period", &self.period)
            .field("missed_tick_behavior", &self.missed)
            .finish()
    }
}
