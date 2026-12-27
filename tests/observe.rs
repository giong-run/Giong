//! `giong::observe`: pulses read from other threads, snapshots, profiles,
//! sources, and tasks named by where they were spawned.

use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong::observe::{self, Source, WorkerState};

fn here(file: &str) -> bool {
    // Windows writes the path with backslashes.
    file.replace('\\', "/").ends_with("tests/observe.rs")
}

/// The longest a test blocks a worker on purpose, so that a failed check
/// ends the test instead of hanging it.
const BLOCK_LIMIT: Duration = Duration::from_secs(60);

#[test]
fn tasks_are_named_by_the_line_that_spawned_them() {
    giong::block_on(async {
        let line = line!() + 2;
        let tasks: Vec<_> = (0..5)
            .map(|_| giong::spawn(giong::time::sleep(Duration::from_secs(60))))
            .collect();
        // Let them start, and arm their timers.
        giong::yield_now().await;
        let snap = observe::snapshot();
        // The five, and nothing else: the main future is not a task.
        assert_eq!(snap.tasks, 5);
        assert_eq!(snap.tasks_by_location.len(), 1);
        let (location, count) = snap.tasks_by_location[0];
        assert!(here(location.file()), "{location}");
        assert_eq!(location.line(), line);
        assert_eq!(count, 5);
        assert_eq!(snap.timers, 5);
        assert_eq!(snap.worker, 0);
        assert_eq!(snap.driver, giong::driver_kind());
        for t in tasks {
            t.abort();
        }
    });
}

#[test]
fn spawn_on_and_spawn_balanced_name_their_caller() {
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let handle = rt.handle();
    rt.run(move |worker| {
        let handle = handle.clone();
        async move {
            if worker != 0 {
                giong::shutdown_signal().await;
                return;
            }
            let on_line = line!() + 1;
            let parked = handle.spawn_on(1, || giong::time::sleep(Duration::from_secs(60)));
            let snap = handle
                .spawn_on(1, || async { observe::snapshot() })
                .await
                .unwrap();
            let lines: Vec<u32> = snap
                .tasks_by_location
                .iter()
                .filter(|(l, _)| here(l.file()))
                .map(|(l, _)| l.line())
                .collect();
            assert!(lines.contains(&on_line), "{lines:?} lacks {on_line}");
            parked.abort();

            let balanced_line = line!() + 1;
            let job = handle.spawn_balanced(|| async { observe::snapshot() });
            let snap = job.await.unwrap();
            assert!(
                snap.tasks_by_location
                    .iter()
                    .any(|(l, _)| here(l.file()) && l.line() == balanced_line),
                "{:?}",
                snap.tasks_by_location
            );
            handle.shutdown();
        }
    })
    .unwrap();
}

#[test]
fn a_pulse_shows_the_task_a_blocked_worker_is_stuck_in() {
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let handle = rt.handle();
    rt.run(move |worker| {
        let handle = handle.clone();
        async move {
            if worker != 0 {
                giong::shutdown_signal().await;
                return;
            }
            // Blocks the thread, the mistake the pulse must expose, until
            // the checks below are done rather than for a fixed time: under
            // Miri or on a loaded machine they can take longer than any.
            let entered = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let (in_task, released) = (entered.clone(), release.clone());
            let line = line!() + 1;
            let blocker = handle.spawn_on(1, move || async move {
                in_task.store(true, Ordering::Release);
                let start = Instant::now();
                while !released.load(Ordering::Acquire) && start.elapsed() < BLOCK_LIMIT {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            // Wait until worker 1 is in it, then check that nothing moves.
            // A worker publishes its counters with relaxed stores, which a
            // reader may see a little late, one counter later than another
            // (Miri does that). Seeing `entered` puts every store worker 1
            // made before it in front of this thread's reads, so the first
            // pulse below is the state the worker blocks in.
            let start = Instant::now();
            while !entered.load(Ordering::Acquire) {
                assert!(start.elapsed() < BLOCK_LIMIT, "{:?}", handle.pulse(1));
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            let first = handle.pulse(1);
            assert!(
                first
                    .polling
                    .is_some_and(|l| here(l.file()) && l.line() == line),
                "{first:?}"
            );
            giong::time::sleep(Duration::from_millis(200)).await;
            let later = handle.pulse(1);
            assert_eq!(later.state, WorkerState::Running);
            assert_eq!(later.polls, first.polls);
            assert_eq!(later.ticks, first.ticks);
            let location = later.polling.expect("polling");
            assert_eq!(location.line(), line);
            release.store(true, Ordering::Release);
            blocker.await.unwrap();

            // Afterwards worker 1 goes back to sleep and polls nothing.
            let start = Instant::now();
            loop {
                let p = handle.pulse(1);
                if p.state == WorkerState::Parked {
                    assert_eq!(p.polling, None);
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(5), "{p:?}");
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            handle.shutdown();
        }
    })
    .unwrap();
}

#[test]
#[cfg_attr(
    miri,
    ignore = "timing: under Miri a 5 ms sleep is often over before the worker parks"
)]
fn counters_go_up_and_idle_time_is_counted() {
    giong::block_on(async {
        let h = giong::handle();
        let before = h.pulse(0);
        for _ in 0..10 {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        let after = h.pulse(0);
        assert!(after.ticks > before.ticks);
        assert!(after.polls >= before.polls + 10);
        assert!(after.parks >= before.parks + 10);
        assert!(
            after.idle >= before.idle + Duration::from_millis(30),
            "{after:?}"
        );
        assert_eq!(after.state, WorkerState::Running, "it is running this code");
        assert!(here(after.polling.expect("the main future").file()));
        assert_eq!(after.driver, Some(giong::driver_kind()));
    });
}

/// A worker with nothing to do sleeps for as long as nothing happens. Its
/// idle time has to grow meanwhile, not only when it next wakes: a reader
/// that takes `1 - idle / window` for how busy a worker is would otherwise
/// see a worker asleep for the whole window as fully busy.
#[test]
#[cfg_attr(miri, ignore = "timing: compares idle time with the clock")]
fn a_sleep_in_progress_counts_as_idle() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let watcher = std::thread::spawn(move || {
        let started = Instant::now();
        while handle.pulse(0).state != WorkerState::Parked {
            assert!(started.elapsed() < BLOCK_LIMIT, "never parked");
            std::thread::sleep(Duration::from_millis(1));
        }
        // Nothing wakes the worker from here on: one sleep, for the whole
        // window and longer.
        let t = Instant::now();
        let before = handle.pulse(0);
        std::thread::sleep(Duration::from_millis(200));
        let after = handle.pulse(0);
        let window = t.elapsed();
        handle.shutdown();
        (before, after, window)
    });
    rt.run(|_| async { giong::shutdown_signal().await })
        .unwrap();
    let (before, after, window) = watcher.join().unwrap();
    let idle = after.idle - before.idle;
    assert!(idle >= Duration::from_millis(190), "{idle:?}");
    assert!(idle <= window, "{idle:?} in {window:?}");
}

/// Read from another thread while the worker goes to sleep and wakes a
/// thousand times a second, idle time never goes down, never passes the
/// time since the runtime was built, and ends at what the sleeps add up to.
#[test]
#[cfg_attr(miri, ignore = "timing: compares idle time with the clock")]
fn idle_time_only_goes_up_while_a_worker_sleeps_and_wakes() {
    let built = Instant::now();
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = std::thread::spawn({
        let (handle, stop) = (handle.clone(), stop.clone());
        move || {
            let mut last = Duration::ZERO;
            while !stop.load(Ordering::Relaxed) {
                let idle = handle.pulse(0).idle;
                assert!(idle >= last, "{idle:?} after {last:?}");
                assert!(idle <= built.elapsed(), "{idle:?}");
                last = idle;
            }
        }
    });
    rt.run(move |_| {
        let stop = stop.clone();
        async move {
            for _ in 0..200 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            stop.store(true, Ordering::Relaxed);
        }
    })
    .unwrap();
    watcher.join().unwrap();
    let end = handle.pulse(0);
    // Each sleep parks the worker once, unless its millisecond has passed
    // before the worker gets to park: then the timer fires without a sleep
    // in the kernel. Under ThreadSanitizer on epoll that happened once in
    // 200 (CI, #146). That skip needs a slow worker, so it stays rare; a
    // worker that stopped parking, or a park counter that missed parks,
    // would still fall far below this bound.
    assert!(end.parks >= 180, "{end:?}");
    assert!(end.idle >= Duration::from_millis(100), "{end:?}");
    assert!(end.idle <= built.elapsed(), "{end:?}");
}

#[test]
fn a_finished_runtime_reads_as_stopped() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    assert_eq!(handle.pulse(0).state, WorkerState::Stopped);
    rt.run(|_| async {}).unwrap();
    let p = handle.pulse(0);
    assert_eq!(p.state, WorkerState::Stopped);
    assert_eq!(p.polling, None);
    assert!(p.polls >= 1);
}

#[test]
fn a_profile_times_polls_by_spawn_location() {
    giong::block_on(async {
        let h = giong::handle();
        assert!(observe::take_profile().is_empty());
        h.set_profiling(true);
        assert!(h.is_profiling());
        // Workers notice at their next batch of tasks: from there on every
        // poll of `busy` is timed, its first too, which `Builder::lifo_slot`
        // (`GIONG_LIFO_SLOT=1`) runs right after this poll.
        giong::yield_now().await;
        let line = line!() + 1;
        let busy = giong::spawn(async {
            for _ in 0..20 {
                let start = Instant::now();
                while start.elapsed() < Duration::from_micros(200) {}
                giong::yield_now().await;
            }
        });
        busy.await.unwrap();
        h.set_profiling(false);
        // Workers notice at their next batch of tasks.
        giong::yield_now().await;
        let profile = observe::take_profile();
        let entry = profile
            .iter()
            .find(|p| here(p.location.file()) && p.location.line() == line)
            .unwrap_or_else(|| panic!("{profile:?}"));
        assert!(entry.polls >= 20, "{entry:?}");
        assert!(entry.total >= Duration::from_millis(4), "{entry:?}");
        assert!(entry.max >= Duration::from_micros(200), "{entry:?}");
        // Longest total first, and taken means gone.
        assert!(profile.windows(2).all(|w| w[0].total >= w[1].total));
        assert!(observe::take_profile().is_empty());

        // Off: nothing is recorded.
        giong::spawn(giong::yield_now()).await.unwrap();
        assert!(observe::take_profile().is_empty());
    });
}

struct Pool {
    open: std::cell::Cell<u64>,
}

impl Source for Pool {
    fn kind(&self) -> &'static str {
        "test pool"
    }
    fn name(&self) -> String {
        "db".into()
    }
    fn stats(&self) -> Vec<(&'static str, u64)> {
        vec![("open", self.open.get())]
    }
}

#[test]
fn sources_report_until_they_are_dropped() {
    giong::block_on(async {
        let pool = Rc::new(Pool {
            open: std::cell::Cell::new(3),
        });
        let source: Weak<dyn observe::Source> = Rc::downgrade(&pool) as _;
        assert!(observe::register(source));
        let snap = observe::snapshot();
        assert_eq!(snap.sources.len(), 1);
        assert_eq!(snap.sources[0].kind, "test pool");
        assert_eq!(snap.sources[0].name, "db");
        assert_eq!(snap.sources[0].stats, vec![("open", 3)]);
        pool.open.set(4);
        assert_eq!(observe::snapshot().sources[0].stats, vec![("open", 4)]);
        drop(pool);
        assert!(observe::snapshot().sources.is_empty());
    });
    // Outside a runtime there is nowhere to register.
    let pool = Rc::new(Pool {
        open: std::cell::Cell::new(0),
    });
    let source: Weak<dyn observe::Source> = Rc::downgrade(&pool) as _;
    assert!(!observe::register(source));
}

#[test]
#[should_panic(expected = "GIONG-E0008")]
fn pulse_of_a_worker_that_does_not_exist_panics() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    rt.handle().pulse(1);
}

/// Polls `fut` to the end through `trace`, as a protocol crate polls a
/// request's handler.
async fn serve_traced<F: std::future::Future>(
    trace: &mut observe::RequestTrace,
    fut: F,
) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(|cx| trace.poll(|| fut.as_mut().poll(cx))).await
}

#[test]
#[cfg_attr(miri, ignore = "timing: compares phases with sleeps")]
fn requests_are_split_into_phases_and_grouped_by_route() {
    use observe::{RequestTrace, Route, Wait};
    static CHECKOUT: Route = Route::from_static("POST /checkout");
    // The slow request's pool wait. Short sleeps can end tens of
    // milliseconds late (a 2 ms one took 45 ms under TSan on macOS), and a
    // Windows runner stalled a fast request for 324 ms in all (a 1 ms pool
    // wait took 171 ms, its write 85 ms) during two hours of repeated
    // suites, which made it the slowest one. So the slow request must stand
    // out by far more than that.
    const SLOW: u64 = 1000;
    let report = giong::block_on(async {
        let h = giong::handle();
        assert!(!h.is_request_tracing());
        h.set_request_tracing(true);
        assert!(h.is_request_tracing());
        // Workers notice at their next batch of tasks.
        giong::yield_now().await;
        for i in 0..20u64 {
            let mut trace = RequestTrace::start("test").expect("tracing is on");
            trace.started();
            serve_traced(&mut trace, async {
                observe::set_route(&CHECKOUT);
                let pool = observe::wait(Wait::Pool, "postgres");
                let ms = if i == 19 { SLOW } else { 1 };
                giong::time::sleep(Duration::from_millis(ms)).await;
                pool.end();
                let _query = observe::wait(Wait::Query, "postgres");
                giong::time::sleep(Duration::from_millis(1)).await;
            })
            .await;
            trace.responded(200);
            giong::time::sleep(Duration::from_millis(2)).await;
            trace.finish();
        }
        // Dropped before its answer was written: abandoned.
        let mut gone = RequestTrace::start("test").unwrap();
        gone.set_route(&CHECKOUT);
        drop(gone);

        // Another task blocks the worker while a request waits.
        let blocker_line = line!() + 1;
        let blocker = giong::spawn(async {
            giong::time::sleep(Duration::from_millis(5)).await;
            std::thread::sleep(Duration::from_millis(30));
        });
        let mut trace = RequestTrace::start("test").unwrap();
        trace.started();
        serve_traced(&mut trace, async {
            observe::set_route(&Route::new("GET /cart"));
            giong::time::sleep(Duration::from_millis(60)).await;
        })
        .await;
        trace.responded(200);
        trace.finish();
        blocker.await.unwrap();

        h.set_request_tracing(false);
        giong::yield_now().await;
        assert!(RequestTrace::start("test").is_none(), "tracing is off");
        (observe::take_requests(), blocker_line)
    });
    let (report, blocker_line) = report;
    assert_eq!(report.worker, 0);
    assert_eq!(report.routes.len(), 2, "{:?}", report.routes);

    let checkout = &report.routes[0];
    assert_eq!(checkout.route, Some(CHECKOUT.clone()));
    assert_eq!(checkout.requests, 20);
    assert_eq!(checkout.abandoned, 1);
    assert!(
        checkout.max >= Duration::from_millis(SLOW + 3),
        "{checkout:?}"
    );
    assert!(
        checkout.quantile(0.5) < Duration::from_millis(SLOW / 2),
        "{checkout:?}"
    );
    let slowest = &checkout.slowest[0];
    assert_eq!(slowest.protocol, "test");
    assert_eq!(slowest.status, 200);
    assert!(
        slowest.pool.total >= Duration::from_millis(SLOW),
        "{slowest:?}"
    );
    assert_eq!(slowest.pool.count, 1);
    assert_eq!(slowest.pool.what, Some("postgres"));
    assert!(
        slowest.query.total >= Duration::from_millis(1),
        "{slowest:?}"
    );
    assert!(slowest.write >= Duration::from_millis(2), "{slowest:?}");
    assert!(slowest.polls >= 3, "{slowest:?}");
    // The phases add up to the whole, but for the time a wait shares with
    // the polls it starts and ends in: a wait's clock runs from inside one
    // poll to inside another, so those parts count twice, and they can
    // never come to more than the polls themselves. Usually microseconds;
    // under ThreadSanitizer on macOS a poll took 1.88 ms and the phases
    // came to 1.9 ms over the whole.
    let sum = slowest.read
        + slowest.poll
        + slowest.pool.total
        + slowest.query.total
        + slowest.upstream.total
        + slowest.other
        + slowest.write;
    assert!(sum >= slowest.total, "{slowest:?}");
    assert!(sum - slowest.total <= slowest.poll, "{slowest:?}");
    // The slowest one stands out in the tail.
    let tail = checkout.breakdown(0.99, 1.0);
    assert_eq!(tail.requests, 1);
    assert!(tail.pool >= Duration::from_millis(SLOW), "{tail:?}");
    // The fast half's 1 ms pool waits: far below the slow one's, with room
    // for sleeps that end late on a busy machine (a Windows runner's ten
    // came to 34.9 ms after two hours of repeated suites).
    let fast = checkout.breakdown(0.0, 0.5);
    assert!(fast.requests >= 10, "{fast:?}");
    assert!(
        fast.pool < Duration::from_millis(SLOW / 10) * fast.requests as u32,
        "{fast:?}"
    );

    let cart = &report.routes[1];
    assert_eq!(cart.route, Some(Route::new("GET /cart")));
    let r = &cart.slowest[0];
    assert!(r.blocked >= Duration::from_millis(25), "{r:?}");
    let by = r.blocked_by.as_ref().expect("the blocking task is named");
    assert!(here(by.location.file()), "{by:?}");
    assert_eq!(by.location.line(), blocker_line);
    assert_eq!(by.route, None);
    let lp = report
        .long_polls
        .iter()
        .find(|p| p.location.line() == blocker_line)
        .expect("the long poll is listed");
    // Its second poll. The first one only starts a sleep, and counts too
    // where the machine takes the thread off its core in the middle of it
    // for a millisecond (once in 286 runs on a Windows runner).
    assert!((1..=2).contains(&lp.polls), "{lp:?}");
    assert!(lp.max >= Duration::from_millis(30), "{lp:?}");
}

#[test]
#[cfg_attr(miri, ignore = "timing: compares phases with sleeps")]
fn a_request_holding_the_worker_is_named_by_its_route() {
    use observe::{RequestTrace, Route};
    let report = giong::block_on(async {
        giong::handle().set_request_tracing(true);
        giong::yield_now().await;
        let slow = giong::spawn(async {
            giong::time::sleep(Duration::from_millis(5)).await;
            let mut trace = RequestTrace::start("test").unwrap();
            trace.started();
            serve_traced(&mut trace, async {
                observe::set_route(&Route::from_static("GET /report"));
                std::thread::sleep(Duration::from_millis(30));
            })
            .await;
            trace.responded(200);
            trace.finish();
        });
        let mut trace = RequestTrace::start("test").unwrap();
        trace.started();
        serve_traced(&mut trace, async {
            observe::set_route(&Route::from_static("GET /fast"));
            giong::time::sleep(Duration::from_millis(50)).await;
        })
        .await;
        trace.responded(200);
        trace.finish();
        slow.await.unwrap();
        observe::take_requests()
    });
    let fast = report
        .routes
        .iter()
        .find(|r| r.route == Some(Route::from_static("GET /fast")))
        .unwrap();
    let by = fast.slowest[0].blocked_by.as_ref().expect("named");
    assert_eq!(by.route, Some(Route::from_static("GET /report")));
    // The request that held the worker is not blocked by itself.
    let report_route = report
        .routes
        .iter()
        .find(|r| r.route == Some(Route::from_static("GET /report")))
        .unwrap();
    assert_eq!(report_route.slowest[0].blocked, Duration::ZERO);
    assert!(report_route.slowest[0].longest_poll >= Duration::from_millis(30));
}

/// A request in flight when tracing is turned off is not counted, even
/// after tracing is turned on again: the time it spent while tracing was
/// off is time no long poll explains (#744).
#[test]
fn a_request_counts_only_in_the_tracing_window_it_began_in() {
    use observe::{RequestTrace, Route};
    static ROUTE: Route = Route::from_static("GET /window");
    let counted = |report: &observe::RequestReport| -> u64 {
        report
            .routes
            .iter()
            .filter(|r| r.route == Some(ROUTE.clone()))
            .map(|r| r.requests + r.abandoned)
            .sum()
    };
    giong::block_on(async {
        let h = giong::handle();
        h.set_request_tracing(true);
        giong::yield_now().await;
        let _ = observe::take_requests();
        let start = || {
            let mut trace = RequestTrace::start("test").expect("tracing is on");
            trace.set_route(&ROUTE);
            trace.started();
            trace.responded(200);
            trace
        };
        // Begun and ended while tracing is on: counted.
        start().finish();
        assert_eq!(counted(&observe::take_requests()), 1);

        // Ended after tracing was turned off.
        let late = start();
        let gone = start();
        h.set_request_tracing(false);
        late.finish();
        drop(gone);
        assert_eq!(counted(&observe::take_requests()), 0);

        // Begun in an earlier window, ended in the next one.
        h.set_request_tracing(true);
        giong::yield_now().await;
        let old = start();
        h.set_request_tracing(false);
        h.set_request_tracing(true);
        giong::yield_now().await;
        old.finish();
        start().finish();
        assert_eq!(counted(&observe::take_requests()), 1);
        h.set_request_tracing(false);
    });
}

/// What the tests above check without timing, so that Miri runs the code
/// that finds the request being served from inside its handler.
#[test]
fn waits_and_routes_reach_the_request_being_served() {
    use observe::{RequestTrace, Route, Wait};
    static ROUTE: Route = Route::from_static("GET /any");
    let report = giong::block_on(async {
        let h = giong::handle();
        h.set_request_tracing(true);
        giong::yield_now().await;
        let mut trace = RequestTrace::start("test").expect("tracing is on");
        trace.started();
        serve_traced(&mut trace, async {
            observe::set_route(&ROUTE);
            let _query = observe::wait(Wait::Query, "redis");
            giong::yield_now().await;
        })
        .await;
        // Outside the handler: belongs to no request.
        drop(observe::wait(Wait::Pool, "redis"));
        trace.responded(204);
        trace.finish();
        drop(RequestTrace::start("test").unwrap());
        h.set_request_tracing(false);
        giong::yield_now().await;
        assert!(RequestTrace::start("test").is_none());
        observe::take_requests()
    });
    let any = report
        .routes
        .iter()
        .find(|r| r.route.as_ref() == Some(&ROUTE))
        .expect("the route is named");
    assert_eq!(any.requests, 1);
    let r = &any.slowest[0];
    assert_eq!(r.status, 204);
    assert_eq!(r.polls, 2);
    assert_eq!(r.query.count, 1);
    assert_eq!(r.query.what, Some("redis"));
    assert_eq!(r.pool.count, 0);
    let unnamed = report.routes.iter().find(|r| r.route.is_none()).unwrap();
    assert_eq!((unnamed.requests, unnamed.abandoned), (0, 1));
}

/// `observe::rests` (hidden, for giong-http's overload control) counts the
/// times a worker ran out of work: sleeps count, and a worker kept busy by
/// a task that computes and yields counts none, even with its timers due.
#[test]
#[cfg_attr(
    miri,
    ignore = "timing: under Miri a 5 ms sleep is due before the worker parks"
)]
fn rests_count_the_times_a_worker_ran_out_of_work() {
    assert_eq!(observe::rests(), None, "outside a worker");
    giong::block_on(async {
        let first = observe::rests().unwrap();
        for _ in 0..3 {
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        let rested = observe::rests().unwrap();
        assert!(rested >= first + 3, "{first} -> {rested}");

        // Busy: a task that computes 1 ms per turn for 50 ms, and a timer
        // due meanwhile, which fires late without a rest in between.
        let until = Instant::now() + Duration::from_millis(50);
        let busy = giong::spawn(async move {
            while Instant::now() < until {
                let turn = Instant::now();
                while turn.elapsed() < Duration::from_millis(1) {
                    std::hint::spin_loop();
                }
                giong::yield_now().await;
            }
        });
        giong::yield_now().await;
        let before = observe::rests().unwrap();
        giong::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(observe::rests().unwrap(), before, "a busy worker rested");
        busy.await.unwrap();
    });
}
