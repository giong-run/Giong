//! Overload control by queueing delay (`Server::max_queue_delay`).
//!
//! A worker runs every task that is ready in turn, so under more load than
//! it can serve, a request that arrives waits behind all the others: the
//! wait grows for everyone before any fixed limit trips, and past the
//! clients' timeouts the server works only on requests nobody waits for.
//! Here each worker measures how long ready work waits for it, and while
//! that wait stays above the target it admits only part of the new
//! requests, so that the ones it admits are served in time.
//!
//! The measurement is a probe: a timer on the worker that asks to run
//! every few milliseconds. Two things bound the wait it sees. How late the
//! timer ran: a timer that fires joins the queue of ready tasks, so its
//! lateness is what any task that became ready then waited (the "event
//! loop lag" of single-threaded servers). And how long the worker has gone
//! without running out of work (`giong::observe::rests`): requests also
//! wait where no timer sees them, in the kernel, when the worker takes only
//! part of what is ready each turn (io_uring hands deferred completions
//! over a few dozen per enter; a readiness driver a batch of events), and
//! nothing waited longer than the worker has been busy. The probe runs only
//! while the worker is given requests, and ends after a quiet spell: an
//! idle worker pays nothing. Once it has run, the worker looks at its
//! driver before each sleep (a system call on epoll and kqueue).
//!
//! The decision follows CoDel and Breakwater. A delay above the target that
//! has lasted [`STANDING`] (a standing queue, not a burst) lowers the share
//! of new requests admitted, the faster the further above the target the
//! delay is; time below the target raises it again at a fixed rate. Both
//! go by the time between probes, not by their number: probes come every
//! few milliseconds while the worker keeps up, and once per long turn when
//! it does not. Requests already admitted always finish. A refused request
//! is answered without running its handler: `503` with `Retry-After` over
//! HTTP/1.1, `REFUSED_STREAM` over HTTP/2, `H3_REQUEST_REJECTED` over
//! HTTP/3, all of which tell the client that nothing was done and it may
//! retry.
//!
//! The state is per thread: a worker is a thread, and its requests never
//! leave it. With several servers on a worker, the shortest target applies of
//! those that are there: a [`Target`] counts for as long as its server
//! accepts connections or has one open.

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

/// How long the delay must stay above the target before fewer requests
/// are admitted: shorter spells are bursts the queue absorbs.
pub(crate) const STANDING: Duration = Duration::from_millis(100);
/// The shortest target `Server::max_queue_delay` takes: timers fire within
/// a millisecond, so a shorter one would be measured mostly as noise.
pub(crate) const MIN_TARGET: Duration = Duration::from_millis(5);
/// The longest target it takes.
pub(crate) const MAX_TARGET: Duration = Duration::from_secs(60);
/// The longest wait between two probes.
const MAX_INTERVAL: Duration = Duration::from_millis(5);
/// What a second below the target adds to the share admitted: from none to
/// all in half a second.
const RAISE_PER_SEC: f64 = 2.0;
/// How fast a delay above the target takes the share down: by a factor of
/// `e` every 1/20 s of a delay far above it, every 1/10 s of a delay twice
/// the target.
const LOWER_PER_SEC: f64 = 20.0;
/// Probes without a request before the probe stops, once all requests are
/// admitted again.
const QUIET_PROBES: u32 = 50;
/// How often a worker says on stderr that it refused requests.
const REPORT_EVERY: Duration = Duration::from_secs(60);

thread_local! {
    /// Kept by the [`Target`]s of this worker's servers, and by the probe
    /// while it runs: a second runtime on the thread starts anew.
    static STATE: RefCell<Weak<State>> = const { RefCell::new(Weak::new()) };
    /// Requests refused since the last report on stderr, and when that was.
    static UNREPORTED: Cell<(u64, Option<Instant>)> = const { Cell::new((0, None)) };
}

/// One worker's view of its own load.
#[derive(Debug, Default)]
struct State {
    /// The targets of the servers on this worker, in nanoseconds, each with
    /// how many have it.
    targets: RefCell<Vec<(u64, usize)>>,
    /// The shortest of them; the last one when there is none left.
    target_ns: Cell<u64>,
    /// How late the last probe ran, in nanoseconds.
    delay_ns: Cell<u64>,
    /// Since when the delay has been above the target, if it is.
    above_since: Cell<Option<Instant>>,
    /// When the last probe was taken in.
    last: Cell<Option<Instant>>,
    /// The share of new requests admitted, 0 to 1.
    admit: Cell<f64>,
    /// Admission credit: each new request adds `admit`, and is admitted
    /// when the credit reaches 1.
    credit: Cell<f64>,
    /// The probe task runs.
    probing: Cell<bool>,
    /// It is among the runtime's sources (`giong::observe::register`).
    shown: Cell<bool>,
    /// Requests seen, admitted or not.
    seen: Cell<u64>,
    /// Requests refused, in all.
    refused: Cell<u64>,
}

impl State {
    fn new() -> Self {
        Self {
            admit: Cell::new(1.0),
            ..Self::default()
        }
    }

    /// One server more with the target `ns`, or one fewer.
    fn count(&self, ns: u64, more: bool) {
        let mut targets = self.targets.borrow_mut();
        match targets.iter_mut().find(|(target, _)| *target == ns) {
            Some((_, servers)) if more => *servers += 1,
            Some((_, servers)) => *servers -= 1,
            None => targets.push((ns, 1)),
        }
        targets.retain(|&(_, servers)| servers > 0);
        if let Some(&(shortest, _)) = targets.iter().min() {
            self.target_ns.set(shortest);
        }
    }

    fn target(&self) -> Duration {
        Duration::from_nanos(self.target_ns.get())
    }

    /// Takes in what one probe measured.
    fn update(&self, delay: Duration, now: Instant) {
        let delay_ns = nanos(delay);
        self.delay_ns.set(delay_ns);
        // Both steps scale with the time since the last probe, which is
        // short while the worker keeps up and one long turn when it does
        // not: per probe, the raises would outrun the cuts.
        let since_last = self
            .last
            .replace(Some(now))
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(STANDING);
        let secs = since_last.as_secs_f64();
        let target = self.target_ns.get();
        if delay_ns <= target {
            self.above_since.set(None);
            self.admit
                .set((self.admit.get() + RAISE_PER_SEC * secs).min(1.0));
            return;
        }
        let since = match self.above_since.get() {
            Some(since) => since,
            None => {
                self.above_since.set(Some(now));
                now
            }
        };
        if now.duration_since(since) < STANDING {
            return;
        }
        let excess = (delay_ns - target) as f64 / delay_ns as f64;
        let admit = self.admit.get() * (-LOWER_PER_SEC * excess * secs).exp();
        self.admit.set(if admit < 0.01 { 0.0 } else { admit });
    }

    /// Whether a new request is admitted.
    fn admit_one(&self) -> bool {
        self.seen.set(self.seen.get().wrapping_add(1));
        let admit = self.admit.get();
        if admit >= 1.0 {
            return true;
        }
        let credit = self.credit.get() + admit;
        if credit >= 1.0 {
            self.credit.set(credit - 1.0);
            return true;
        }
        self.credit.set(credit);
        self.refused.set(self.refused.get() + 1);
        self.note_refused();
        false
    }

    fn note_refused(&self) {
        let (count, last) = UNREPORTED.get();
        let now = Instant::now();
        if last.is_some_and(|last| now.duration_since(last) < REPORT_EVERY) {
            UNREPORTED.set((count + 1, last));
            return;
        }
        UNREPORTED.set((0, Some(now)));
        let _ = writeln!(
            std::io::stderr(),
            "giong-http: GIONG-E1135 refused {} request(s) on this worker: the time ready work \
             waits for it ({} ms) stayed above max_queue_delay ({} ms), and it admits {:.0}% of \
             new requests; see docs/errors/E1135.md",
            count + 1,
            self.delay_ns.get() / 1_000_000,
            self.target_ns.get() / 1_000_000,
            self.admit.get() * 100.0,
        );
    }
}

impl giong::observe::Source for State {
    fn kind(&self) -> &'static str {
        "giong-http overload control"
    }

    fn name(&self) -> String {
        format!("max_queue_delay {} ms", self.target().as_millis())
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        vec![
            ("queue_delay_us", self.delay_ns.get() / 1_000),
            ("target_us", self.target_ns.get() / 1_000),
            (
                "admitting_percent",
                (self.admit.get() * 100.0).round() as u64,
            ),
            ("refused", self.refused.get()),
        ]
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// The target a server stores for `Server::max_queue_delay(delay)`, in
/// microseconds: 0 for off, else `delay` within [`MIN_TARGET`] and
/// [`MAX_TARGET`].
pub(crate) fn target_us(delay: Duration) -> u32 {
    if delay.is_zero() {
        return 0;
    }
    let delay = delay.clamp(MIN_TARGET, MAX_TARGET);
    u32::try_from(delay.as_micros()).unwrap_or(u32::MAX)
}

/// The `max_queue_delay` of a server on this worker, which counts among
/// those of the worker's servers until this is dropped: it is part of the
/// configuration that the accept loop and its connections, which outlive it,
/// share (`server::SharedConfig`). What another worker answers for this one
/// (`rescue_after`) goes by that worker's own.
#[derive(Debug)]
pub(crate) struct Target {
    ns: u64,
    state: Rc<State>,
}

impl Target {
    /// `None` for a server without one (`target_us` is 0).
    pub(crate) fn new(target_us: u32) -> Option<Self> {
        if target_us == 0 {
            return None;
        }
        let state = STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.upgrade().unwrap_or_else(|| {
                let state = Rc::new(State::new());
                *s = Rc::downgrade(&state);
                state
            })
        });
        let ns = nanos(Duration::from_micros(u64::from(target_us)));
        state.count(ns, true);
        Some(Self { ns, state })
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.state.count(self.ns, false);
    }
}

/// Whether this worker admits a new request (or connection), for a server that
/// has a [`Target`] on it. Starts the worker's probe if it is not running.
pub(crate) fn admit() -> bool {
    let Some(state) = STATE.with(|s| s.borrow().upgrade()) else {
        return true;
    };
    if !state.probing.replace(true) {
        if !state.shown.get() {
            let source: Weak<dyn giong::observe::Source> = Rc::downgrade(&state) as _;
            state.shown.set(giong::observe::register(source));
        }
        // For every request of the worker: outside the budget of the task that
        // the first one came in on.
        let probe = probe(state.clone());
        drop(giong::budget::outside(|| giong::spawn(probe)));
    }
    state.admit_one()
}

/// How long the probe waits between looks: a quarter of the target, at
/// most [`MAX_INTERVAL`].
fn interval(target: Duration) -> Duration {
    (target / 4).min(MAX_INTERVAL)
}

/// Measures how late a timer on this worker runs, until the worker has
/// had no request for [`QUIET_PROBES`] looks and admits every request.
async fn probe(state: Rc<State>) {
    let mut quiet = 0;
    let mut seen = state.seen.get();
    let mut rests = giong::observe::rests().unwrap_or_default();
    let mut busy_since = Instant::now();
    loop {
        let every = interval(state.target());
        let due = Instant::now() + every;
        giong::time::sleep(every).await;
        let now = Instant::now();
        let late = now.saturating_duration_since(due);
        // Whether the worker ran out of work since the last look: then
        // nothing waited for it, not in its run queue and not in the kernel,
        // where requests wait unseen by a timer when the worker takes only
        // part of what is ready each turn (io_uring hands deferred
        // completions over a few dozen per enter). Until it does, the
        // wait is at least as long as it has been busy.
        let rests_now = giong::observe::rests().unwrap_or_default();
        let rested = rests_now != rests;
        rests = rests_now;
        if rested {
            busy_since = now.checked_sub(late).unwrap_or(now);
        }
        let delay = late.max(now.saturating_duration_since(busy_since));
        state.update(delay, now);
        let now_seen = state.seen.get();
        if now_seen == seen {
            quiet += 1;
            if quiet >= QUIET_PROBES && state.admit.get() >= 1.0 {
                state.delay_ns.set(0);
                state.probing.set(false);
                return;
            }
        } else {
            quiet = 0;
            seen = now_seen;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong::budget::{Budget, Limits};

    const MS: Duration = Duration::from_millis(1);

    fn state(target: Duration) -> State {
        let state = State::new();
        state.count(nanos(target), true);
        state
    }

    #[test]
    fn a_burst_refuses_nothing_and_a_standing_queue_does() {
        let s = state(20 * MS);
        let t = Instant::now();
        // 90 ms above the target: a burst.
        for i in 0..=18 {
            s.update(60 * MS, t + 5 * MS * i);
        }
        assert_eq!(s.admit.get(), 1.0);
        // Past 100 ms: each 5 ms takes the share down by e^(-20 * 2/3 * 0.005),
        // here the 10 ms since the last probe.
        s.update(60 * MS, t + 100 * MS);
        let step = (-LOWER_PER_SEC * 2.0 / 3.0 * 0.005).exp();
        assert!(
            (s.admit.get() - step.powi(2)).abs() < 1e-9,
            "{}",
            s.admit.get()
        );
        // 20 ms in one long turn take as much off as in short ones.
        s.update(60 * MS, t + 120 * MS);
        assert!((s.admit.get() - step.powi(6)).abs() < 1e-9);
        for i in 1..=200 {
            s.update(60 * MS, t + 120 * MS + 5 * MS * i);
        }
        assert_eq!(s.admit.get(), 0.0, "a delay that stays high refuses all");
        // Below the target, it climbs back by 2 a second, a gap between
        // probes counting for at most STANDING.
        let back = t + 2 * STANDING * 10;
        s.update(MS, back);
        assert!((s.admit.get() - RAISE_PER_SEC * 0.1).abs() < 1e-9);
        s.update(MS, back + 50 * MS);
        assert!((s.admit.get() - RAISE_PER_SEC * 0.15).abs() < 1e-9);
        assert_eq!(s.above_since.get(), None);
        // Half a second later, all of them.
        for i in 1..=100 {
            s.update(MS, back + 50 * MS + 5 * MS * i);
        }
        assert_eq!(s.admit.get(), 1.0);
    }

    #[test]
    fn one_late_probe_after_a_blocked_worker_is_a_burst() {
        let s = state(20 * MS);
        let t = Instant::now();
        s.update(MS, t);
        // The worker was blocked 300 ms: one very late probe.
        s.update(300 * MS, t + 305 * MS);
        assert_eq!(s.admit.get(), 1.0);
        s.update(MS, t + 310 * MS);
        assert_eq!(s.admit.get(), 1.0);
    }

    /// It measures for every request of the worker, for as long as there are
    /// any: not in a place that the tenant with the first one has paid for.
    #[test]
    fn the_probe_is_outside_the_budget_of_the_first_request() {
        giong::block_on(async {
            let server = Target::new(target_us(20 * MS)).unwrap();
            let tenant = Budget::new("tenant", Limits::new().tasks(1));
            let first = tenant.spawn(async { admit() });
            assert!(first.await.await.unwrap());
            assert!(server.state.probing.get());
            assert_eq!(tenant.stats().tasks.used, 0);
        });
    }

    /// The shortest of the targets that are there, in whatever order servers
    /// come and go.
    #[test]
    fn the_shortest_target_of_those_there_counts() {
        let server = |ms: u32| Target::new(target_us(ms * MS)).unwrap();
        let long = server(2000);
        let state = long.state.clone();
        let shows = || state.target().as_millis();
        assert_eq!(shows(), 2000);
        let (short, middle, twin) = (server(5), server(20), server(5));
        assert!(Rc::ptr_eq(&state, &twin.state), "one for the worker");
        assert_eq!(shows(), 5);
        drop(short);
        assert_eq!(shows(), 5, "another one has it");
        drop(twin);
        assert_eq!(shows(), 20);
        drop(long);
        assert_eq!(shows(), 20);
        drop(middle);
        assert!(state.targets.borrow().is_empty());
        let _next = server(50);
        assert_eq!(shows(), 50);
        assert!(Target::new(0).is_none());
    }

    #[test]
    fn the_share_admitted_is_kept_exactly() {
        let s = state(20 * MS);
        s.admit.set(0.25);
        let admitted = (0..1000).filter(|_| s.admit_one()).count();
        assert_eq!(admitted, 250);
        assert_eq!(s.refused.get(), 750);
        s.admit.set(0.0);
        assert!(!(0..100).any(|_| s.admit_one()));
    }

    #[test]
    fn targets_are_bounded() {
        assert_eq!(target_us(Duration::ZERO), 0);
        assert_eq!(target_us(Duration::from_nanos(1)), 5_000);
        assert_eq!(target_us(Duration::from_millis(20)), 20_000);
        assert_eq!(target_us(Duration::from_secs(3600)), 60_000_000);
        assert_eq!(interval(Duration::from_millis(8)), Duration::from_millis(2));
        assert_eq!(interval(Duration::from_secs(1)), MAX_INTERVAL);
    }
}
