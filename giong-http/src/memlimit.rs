//! What the servers do under the runtime's memory limit
//! (`giong::Builder::memory_limit`): the runtime's own thread reads how much
//! of the limit is left and sets a stage (`giong::observe::MemoryStage`);
//! here the servers act on it.
//!
//! - `Pause`: an HTTP/1.1 connection that holds part of a request stops
//!   receiving until the stage is lower again (or its request deadline
//!   passes): the client waits on TCP's back-pressure instead of filling
//!   memory, and nothing is lost.
//! - `Refuse`: new connections and new requests are refused (`503` with
//!   `Retry-After`, `REFUSED_STREAM`, `H3_REQUEST_REJECTED`; GIONG-E0082),
//!   like the refusals of `max_queue_delay`.
//! - `Cut`: of the connections paused, the one holding the most bytes is
//!   closed (GIONG-E0083), at most every [`CUT_EVERY`] in the process.
//!
//! The servers find the stage through a thread-local the accept loop sets
//! when it starts on a worker (a thread runs one runtime at a time, and its
//! servers' accept loops start before their connections). Without a limit
//! a check is one thread-local load.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use giong::observe::{MemoryGauge, MemoryStage};

/// The shortest time between two cuts in the process.
pub(crate) const CUT_EVERY: Duration = Duration::from_millis(100);
/// How long admissions take to come back to all new work once the stage
/// is below `Refuse` (see [`refusing`]).
pub(crate) const RECOVER: Duration = Duration::from_secs(1);
/// How often a paused connection looks at the stage again.
const LOOK_EVERY: Duration = Duration::from_millis(10);

thread_local! {
    /// The runtime of this worker has a memory limit.
    static ON: Cell<bool> = const { Cell::new(false) };
    static GAUGE: RefCell<Option<MemoryGauge>> = const { RefCell::new(None) };
    /// Since when this worker has been admitting work again after refusing.
    static RECOVERY: Cell<Recovery> = const {
        Cell::new(Recovery {
            since: None,
            credit: 0.0,
        })
    };
    /// The connections of this worker paused for memory, with what they
    /// hold.
    static PAUSED: RefCell<Vec<Rc<Paused>>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    /// A stage the unit tests set on their worker, in place of a limit.
    pub(crate) static FORCED: Cell<Option<MemoryStage>> = const { Cell::new(None) };
}

/// When the next cut may come, in nanoseconds since [`epoch`].
static NEXT_CUT_NS: AtomicU64 = AtomicU64::new(0);

/// Called by an accept loop as it starts on a worker, and by
/// `Server::serve_connection`: looks up the runtime's memory limit, so that
/// a runtime that follows on the same thread does not see the last one's.
pub(crate) fn attach() {
    let gauge = giong::observe::memory_gauge();
    let _ = ON.try_with(|on| on.set(gauge.is_some()));
    let _ = GAUGE.try_with(|g| *g.borrow_mut() = gauge);
}

/// The stage now; `Normal` without a limit.
#[inline]
pub(crate) fn stage() -> MemoryStage {
    if !on() {
        return MemoryStage::Normal;
    }
    stage_slow()
}

#[cold]
#[inline(never)]
fn stage_slow() -> MemoryStage {
    #[cfg(test)]
    if let Some(stage) = FORCED.with(Cell::get) {
        return stage;
    }
    GAUGE
        .try_with(|g| g.borrow().as_ref().map(MemoryGauge::stage))
        .ok()
        .flatten()
        .unwrap_or(MemoryStage::Normal)
}

/// New connections and requests are refused now (GIONG-E0082), unless
/// the server is `exempt` (`Server::ignore_memory_limit`).
///
/// For [`RECOVER`] after the stage was last seen at `Refuse` or above,
/// only a share of new work is admitted, growing from none to all: the
/// clients refused meanwhile retry together, and admitted at once their
/// requests would take back in an instant what the refusals gave back.
#[inline]
pub(crate) fn refusing(exempt: bool) -> bool {
    if exempt || !on() {
        return false;
    }
    refusing_slow()
}

/// The runtime of this worker has a memory limit (or a test forced a
/// stage).
#[inline]
fn on() -> bool {
    #[cfg(test)]
    if FORCED.with(Cell::get).is_some() {
        return true;
    }
    ON.try_with(Cell::get).unwrap_or(false)
}

#[cold]
#[inline(never)]
fn refusing_slow() -> bool {
    let refuse = stage() >= MemoryStage::Refuse;
    RECOVERY
        .try_with(|r| {
            let now = Instant::now();
            if refuse {
                r.set(Recovery {
                    since: Some(now),
                    credit: 0.0,
                });
                return true;
            }
            let mut rec = r.get();
            let Some(since) = rec.since else {
                return false;
            };
            let gone = now.saturating_duration_since(since);
            if gone >= RECOVER {
                r.set(Recovery::default());
                return false;
            }
            // Credit grows with the share admitted now, for each request.
            rec.credit += gone.as_secs_f64() / RECOVER.as_secs_f64();
            let admit = rec.credit >= 1.0;
            if admit {
                rec.credit -= 1.0;
            }
            r.set(rec);
            !admit
        })
        .unwrap_or(refuse)
}

/// Connections that hold part of a request stop receiving now, unless the
/// server is `exempt`.
#[inline]
pub(crate) fn pausing(exempt: bool) -> bool {
    stage() >= MemoryStage::Pause && !exempt
}

/// A worker coming back from refusing (see [`refusing`]).
#[derive(Clone, Copy, Debug, Default)]
struct Recovery {
    /// When the stage was last seen at `Refuse` or above.
    since: Option<Instant>,
    /// Admissions owed, in requests: one is admitted each time it reaches 1.
    credit: f64,
}

/// A connection paused for memory.
struct Paused {
    /// The bytes it holds.
    bytes: u64,
    /// It is the one to close.
    cut: Cell<bool>,
}

/// How a pause ended.
pub(crate) enum Resumed {
    /// The stage is lower again, or the deadline passed: receive.
    Go,
    /// Close the connection, which held the most bytes (it was reported).
    Cut,
}

/// Waits while the stage is `Pause` or higher, for a connection holding
/// `bytes`, until `deadline`. In the `Cut` stage, at most every
/// [`CUT_EVERY`] in the process, the paused connection of this worker that
/// holds the most is told to close.
///
/// Cancel safe: a dropped wait leaves the list of paused connections.
pub(crate) async fn pause(bytes: u64, deadline: Instant) -> Resumed {
    let me = Rc::new(Paused {
        bytes,
        cut: Cell::new(false),
    });
    let _listed = Listed::new(me.clone());
    loop {
        if me.cut.get() {
            report_cut(bytes);
            return Resumed::Cut;
        }
        let stage = stage();
        if stage < MemoryStage::Pause {
            return Resumed::Go;
        }
        let now = Instant::now();
        if now >= deadline {
            return Resumed::Go;
        }
        if stage == MemoryStage::Cut && claim_cut() {
            pick_cut();
            // A forced `Cut` cuts once: the unit test that forces it lowers
            // it again only after it has seen the cut from another thread,
            // which a slow machine can make later than `CUT_EVERY` (#1092).
            #[cfg(test)]
            FORCED.with(|f| {
                if f.get() == Some(MemoryStage::Cut) {
                    f.set(Some(MemoryStage::Pause));
                }
            });
            continue;
        }
        giong::time::sleep(LOOK_EVERY.min(deadline - now)).await;
    }
}

/// Keeps a paused connection in the worker's list while it waits.
struct Listed(Rc<Paused>);

impl Listed {
    fn new(paused: Rc<Paused>) -> Self {
        PAUSED.with(|list| list.borrow_mut().push(paused.clone()));
        Self(paused)
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        let _ = PAUSED.try_with(|list| {
            let mut list = list.borrow_mut();
            if let Some(i) = list.iter().position(|p| Rc::ptr_eq(p, &self.0)) {
                list.swap_remove(i);
            }
            if list.is_empty() {
                // A flood of paused connections leaves no list behind.
                list.shrink_to(0);
            }
        });
    }
}

/// Marks the paused connection of this worker that holds the most.
fn pick_cut() {
    PAUSED.with(|list| {
        if let Some(p) = list
            .borrow()
            .iter()
            .filter(|p| !p.cut.get() && p.bytes > 0)
            .max_by_key(|p| p.bytes)
        {
            p.cut.set(true);
        }
    });
}

/// Takes the process's next cut, if [`CUT_EVERY`] has passed since the
/// last one.
fn claim_cut() -> bool {
    let now = nanos_since_epoch();
    let next = NEXT_CUT_NS.load(Ordering::Relaxed);
    now >= next
        && NEXT_CUT_NS
            .compare_exchange(
                next,
                now + CUT_EVERY.as_nanos() as u64,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
}

fn nanos_since_epoch() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    // Never 0, so that the first claim always passes.
    epoch.elapsed().as_nanos() as u64 + 1
}

#[cold]
fn report_cut(bytes: u64) {
    let left = GAUGE
        .try_with(|g| g.borrow().as_ref().map(MemoryGauge::memory))
        .ok()
        .flatten()
        .and_then(|m| {
            let limit = m.limit?;
            (limit > 0).then(|| limit.saturating_sub(m.used) as f64 * 100.0 / limit as f64)
        })
        .unwrap_or(0.0);
    use std::io::Write as _;
    let _ = writeln!(
        std::io::stderr(),
        "giong-http: {} closed a connection holding {bytes} bytes of request data, to stay \
         under the memory limit ({left:.1}% left); see docs/errors/E0083.md",
        giong::error::Code::MemoryLimitCut,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_limit_nothing_is_refused_or_paused() {
        assert_eq!(stage(), MemoryStage::Normal);
        assert!(!refusing(false));
        assert!(!pausing(false));
    }

    #[test]
    fn after_refusing_new_work_comes_back_gradually() {
        FORCED.with(|f| f.set(Some(MemoryStage::Refuse)));
        assert!(refusing(false));
        assert!(!refusing(true), "an exempt server is never refused");
        FORCED.with(|f| f.set(Some(MemoryStage::Normal)));
        // At first, nearly everything is still refused.
        let refused = (0..100).filter(|_| refusing(false)).count();
        assert!(refused > 90, "{refused}");
        std::thread::sleep(RECOVER / 2);
        let refused = (0..100).filter(|_| refusing(false)).count();
        assert!((20..=80).contains(&refused), "{refused}");
        std::thread::sleep(RECOVER);
        assert!(!refusing(false));
        FORCED.with(|f| f.set(None));
    }

    #[test]
    fn the_biggest_paused_connection_is_cut() {
        let small = Rc::new(Paused {
            bytes: 10,
            cut: Cell::new(false),
        });
        let big = Rc::new(Paused {
            bytes: 1000,
            cut: Cell::new(false),
        });
        let a = Listed::new(small.clone());
        let b = Listed::new(big.clone());
        pick_cut();
        assert!(big.cut.get());
        assert!(!small.cut.get());
        drop(b);
        pick_cut();
        assert!(small.cut.get());
        drop(a);
        PAUSED.with(|list| assert!(list.borrow().is_empty()));
    }
}
