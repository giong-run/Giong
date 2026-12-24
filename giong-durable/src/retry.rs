//! How often a step is tried.

use std::time::Duration;

/// How often a failing step is tried, and how long the workflow waits in
/// between: 5 attempts, 1, 2, 4 and 8 seconds apart, unless changed.
///
/// ```
/// use giong_durable::Retry;
/// use std::time::Duration;
///
/// let patient = Retry::new().attempts(20).first_wait(Duration::from_millis(100));
/// # let _ = patient;
/// ```
///
/// The attempts are counted in memory: a workflow that goes on after a
/// crash starts its step's count again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    attempts: u32,
    first: Duration,
    longest: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry::new()
    }
}

impl Retry {
    /// 5 attempts; 1 second before the second, twice as long before each one
    /// after it, at most 1 minute.
    pub fn new() -> Self {
        Retry {
            attempts: 5,
            first: Duration::from_secs(1),
            longest: Duration::from_secs(60),
        }
    }

    /// One attempt: the first failure is recorded.
    pub fn never() -> Self {
        Retry::new().attempts(1)
    }

    /// At most `n` attempts, the first one included (at least 1). With
    /// `u32::MAX` it is tried until it succeeds, or fails with a
    /// [`permanent`](crate::Failure::permanent) failure.
    pub fn attempts(mut self, n: u32) -> Self {
        self.attempts = n.max(1);
        self
    }

    /// The wait before the second attempt; each wait after it is twice as
    /// long as the one before.
    pub fn first_wait(mut self, wait: Duration) -> Self {
        self.first = wait;
        self
    }

    /// No wait is longer than this.
    pub fn longest_wait(mut self, wait: Duration) -> Self {
        self.longest = wait;
        self
    }

    /// The wait after `attempt` (1 for the first) failed, or `None` when
    /// there is no further attempt.
    pub(crate) fn after(&self, attempt: u32) -> Option<Duration> {
        if attempt >= self.attempts {
            return None;
        }
        Some(doubling(self.first, self.longest, attempt))
    }
}

/// `first`, doubled for each attempt after the first, at most `longest`.
pub(crate) fn doubling(first: Duration, longest: Duration, attempt: u32) -> Duration {
    let factor = 1u32
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(u32::MAX);
    first.saturating_mul(factor).min(longest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_double_up_to_the_longest_and_the_attempts_end() {
        let r = Retry::new().attempts(9);
        let secs: Vec<u64> = (1..9).map(|a| r.after(a).unwrap().as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(r.after(9), None);
        assert_eq!(Retry::never().after(1), None);
        assert_eq!(Retry::new().attempts(0).after(1), None);
        let forever = Retry::new().attempts(u32::MAX);
        assert_eq!(forever.after(1000), Some(Duration::from_secs(60)));
    }
}
