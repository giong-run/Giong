//! Without the `unstable-record` feature: the clock read that recording
//! would log, and nothing else. It compiles to `Instant::now()`.

use std::time::Instant;

/// The time, as task-visible code reads it.
#[inline(always)]
pub(crate) fn now() -> Instant {
    Instant::now()
}
