//! The blocking and compute lanes: `spawn_blocking`, `spawn_compute`,
//! `try_spawn_compute` and their `Handle` forms.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use giong::error::{self, Code};
use giong::time::sleep;

fn thread_name() -> String {
    std::thread::current().name().unwrap_or("").to_owned()
}

#[cfg(unix)]
fn nice() -> i32 {
    // SAFETY: plain syscall; `who == 0` is the calling thread on Linux.
    unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
}

/// Windows has no nice values: the calling thread's priority level
/// (`THREAD_PRIORITY_NORMAL` is 0, `THREAD_PRIORITY_BELOW_NORMAL` -1).
#[cfg(windows)]
fn nice() -> i32 {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
    // SAFETY: the pseudo handle of the calling thread is always valid.
    unsafe { GetThreadPriority(GetCurrentThread()) }
}

/// The calling thread's quality-of-service class.
#[cfg(target_os = "macos")]
fn qos_class() -> u32 {
    let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
    let mut relative = 0;
    // SAFETY: valid pointers for the two outputs.
    unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative) };
    class as u32
}

#[test]
fn a_lane_handle_can_be_sent_to_other_threads() {
    fn assert_send_sync<T: Send + Sync + Unpin>() {}
    assert_send_sync::<giong::BlockingHandle<Vec<u8>>>();
}

#[test]
fn a_blocking_closure_runs_on_a_lane_thread_and_gives_its_value() {
    giong::block_on(async {
        let worker = std::thread::current().id();
        let (name, id, prio) =
            giong::spawn_blocking(|| (thread_name(), std::thread::current().id(), nice()))
                .await
                .unwrap();
        assert_eq!(name, "giong-lane-block");
        assert_ne!(id, worker);
        assert_eq!(prio, nice(), "blocking threads keep the workers' priority");
    });
}

#[test]
fn a_compute_closure_runs_below_the_workers_priority() {
    giong::block_on(async {
        let (name, prio) = giong::spawn_compute(|| (thread_name(), nice()))
            .await
            .unwrap();
        assert_eq!(name, "giong-lane-cpu");
        // Ten above the workers' nice value, whatever the process was
        // started at (`nice -n 15 cargo test`), up to the highest there is.
        #[cfg(target_os = "linux")]
        assert_eq!(prio, (nice() + 10).min(19));
        // Windows: one level below the workers' (`THREAD_PRIORITY_BELOW_NORMAL`).
        #[cfg(windows)]
        assert_eq!(prio, nice() - 1);
        // The nice value is the process's on macOS: the compute thread takes
        // a lower QoS class and leaves the workers' priority alone.
        #[cfg(target_os = "macos")]
        {
            assert_eq!(prio, nice(), "the workers keep their priority");
            let qos = giong::spawn_compute(qos_class).await.unwrap();
            assert_eq!(qos, libc::qos_class_t::QOS_CLASS_UTILITY as u32);
        }
    });
}

/// The compute lane's nice value is the workers' plus 10, not 10: a runtime
/// whose workers run 5 above the test's own nice value has compute threads 15
/// above it, and one whose workers run 15 above has them at 19, the highest
/// there is, where 10 would be above its workers. A compute thread started
/// by a compute closure gets the lane's value too, not ten more.
#[cfg(target_os = "linux")]
#[test]
fn the_compute_lane_stays_below_workers_that_run_at_a_nice_value_of_their_own() {
    let start = nice();
    for step in [5, 15] {
        let base = (start + step).min(19);
        std::thread::spawn(move || {
            // A thread may always lower its own priority.
            // SAFETY: plain syscall; `who == 0` is the calling thread.
            assert_eq!(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, base) }, 0);
            giong::Builder::new()
                .workers(1)
                .compute_threads(2)
                .block_on(async move {
                    assert_eq!(nice(), base, "the worker has its thread's nice value");
                    let h = giong::handle();
                    let (outer, inner) = giong::spawn_compute(move || {
                        // This thread is busy, so the second closure gets a
                        // thread of its own, started from this one.
                        let (tx, rx) = std::sync::mpsc::channel();
                        let second = h.spawn_compute(move || tx.send(nice()).unwrap());
                        // Bounded, so that a second thread that never starts
                        // fails this test by name instead of hanging it.
                        let inner = rx
                            .recv_timeout(Duration::from_secs(30))
                            .expect("the second compute closure never ran");
                        drop(second);
                        (nice(), inner)
                    })
                    .await
                    .unwrap();
                    let lane = (base + 10).min(19);
                    assert_eq!(outer, lane, "workers at nice {base}");
                    assert_eq!(inner, lane, "started by a compute thread");
                    assert!(outer >= base, "above the workers");
                })
                .unwrap();
        })
        .join()
        .unwrap();
    }
}

/// A blocking-lane thread started by a compute-lane closure (through a
/// `Handle`, when every blocking thread is busy) inherits the compute lane's
/// nice +10. It must not keep it for the blocking closures that come later:
/// it goes back to the workers' nice value where the process may raise its
/// priority, and otherwise ends once it has served the jobs queued.
#[cfg(target_os = "linux")]
#[test]
fn a_blocking_thread_started_from_the_compute_lane_gives_later_closures_normal_priority() {
    // One blocking thread at most: the one the compute closure starts.
    giong::Builder::new()
        .workers(1)
        .max_blocking_threads(1)
        .block_on(async {
            let base = nice();
            let h = giong::handle();
            let first = giong::spawn_compute(move || h.spawn_blocking(nice))
                .await
                .unwrap()
                .await
                .unwrap();
            // Raised back (CAP_SYS_NICE) or still the compute lane's.
            assert!(first == base || first == (base + 10).min(19), "{first}");
            // A thread still serving the queue may take the next closure:
            // what matters is that it does not stay.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let later = giong::spawn_blocking(nice).await.unwrap();
                if later == base {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "blocking closures still run at nice {later}, the workers at {base}"
                );
                sleep(Duration::from_millis(10)).await;
            }
        })
        .unwrap();
}

#[test]
fn a_blocked_closure_does_not_stall_the_worker() {
    giong::block_on(async {
        let job = giong::spawn_blocking(|| std::thread::sleep(Duration::from_millis(300)));
        // The worker keeps running timers while the closure sleeps.
        let start = Instant::now();
        let mut ticks = 0;
        while !job.is_finished() {
            sleep(Duration::from_millis(10)).await;
            ticks += 1;
        }
        job.await.unwrap();
        assert!(ticks >= 10, "only {ticks} ticks in {:?}", start.elapsed());
    });
}

#[test]
fn a_panic_in_a_closure_reaches_the_handle_not_the_worker() {
    giong::block_on(async {
        let err = giong::spawn_blocking(|| -> u8 { panic!("boom") })
            .await
            .unwrap_err();
        assert!(err.is_panic());
        let payload = err.try_into_panic().ok().unwrap();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"boom"));
        let err = giong::spawn_compute(|| -> u8 { panic!("boom") })
            .await
            .unwrap_err();
        assert!(err.is_panic());
        // The lane thread survived and takes the next closure.
        assert_eq!(giong::spawn_compute(|| 7).await.unwrap(), 7);
    });
}

#[test]
fn abort_stops_a_closure_that_has_not_started() {
    giong::Builder::new()
        .compute_threads(1)
        .block_on(async {
            let (release, wait) = mpsc::channel::<()>();
            let busy = giong::spawn_compute(move || wait.recv().unwrap());
            let ran = Arc::new(AtomicBool::new(false));
            let r = ran.clone();
            let queued = giong::spawn_compute(move || r.store(true, Ordering::SeqCst));
            assert!(queued.abort());
            assert!(queued.is_finished());
            assert!(queued.await.unwrap_err().is_cancelled());
            release.send(()).unwrap();
            busy.await.unwrap();
            // A closure that ran cannot be aborted any more.
            let done = giong::spawn_compute(|| 1);
            while !done.is_finished() {
                giong::yield_now().await;
            }
            assert!(!done.abort());
            assert_eq!(done.await.unwrap(), 1);
            assert!(!ran.load(Ordering::SeqCst));
        })
        .unwrap();
}

#[test]
fn try_spawn_compute_sheds_once_the_backlog_is_full() {
    giong::Builder::new()
        .compute_threads(1)
        .compute_backlog(2)
        .block_on(async {
            let gate = Arc::new(Barrier::new(2));
            let g = gate.clone();
            let busy = giong::spawn_compute(move || {
                g.wait();
            });
            // Wait until the thread holds the first closure, so the rest queue.
            while giong::handle().lane_stats().compute.queued != 0 {
                giong::yield_now().await;
            }
            let a = giong::try_spawn_compute(|| 1).unwrap();
            let b = giong::try_spawn_compute(|| 2).unwrap();
            let err = giong::try_spawn_compute(|| 3).unwrap_err();
            assert_eq!(error::code(&err), Some(Code::ComputeBusy));
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
            // spawn_compute itself never refuses.
            let c = giong::spawn_compute(|| 4);
            gate.wait();
            busy.await.unwrap();
            assert_eq!(a.await.unwrap() + b.await.unwrap() + c.await.unwrap(), 7);
        })
        .unwrap();
}

#[test]
fn the_blocking_lane_never_has_more_threads_than_its_limit() {
    giong::Builder::new()
        .max_blocking_threads(2)
        .block_on(async {
            let running = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let jobs: Vec<_> = (0..8)
                .map(|i| {
                    let running = running.clone();
                    let peak = peak.clone();
                    giong::spawn_blocking(move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        running.fetch_sub(1, Ordering::SeqCst);
                        i
                    })
                })
                .collect();
            let stats = giong::handle().lane_stats().blocking;
            assert!(stats.threads <= 2, "{stats:?}");
            assert_eq!(stats.max_threads, 2);
            let mut sum = 0;
            for job in jobs {
                sum += job.await.unwrap();
            }
            assert_eq!(sum, 28);
            assert_eq!(peak.load(Ordering::SeqCst), 2);
            // A job is counted just after its handle has its value, so the
            // last count can trail the last `await` by a moment.
            let mut completed = 0;
            for _ in 0..200 {
                completed = giong::handle().lane_stats().blocking.completed;
                if completed == 8 {
                    break;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(completed, 8);
        })
        .unwrap();
}

#[test]
fn the_handle_spawns_from_a_plain_thread() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let h = handle.clone();
    let from_outside = std::thread::spawn(move || (h.spawn_blocking(|| 40), h.spawn_compute(|| 2)))
        .join()
        .unwrap();
    let from_outside = std::sync::Mutex::new(Some(from_outside));
    rt.run(move |_| {
        let (a, b) = from_outside.lock().unwrap().take().unwrap();
        let handle = handle.clone();
        async move {
            assert_eq!(a.await.unwrap() + b.await.unwrap(), 42);
            handle.shutdown();
        }
    })
    .unwrap();
}

#[test]
fn closures_that_have_not_started_are_cancelled_when_the_runtime_stops() {
    let rt = giong::Builder::new().compute_threads(1).build().unwrap();
    let handle = rt.handle();
    let (release, wait) = mpsc::channel::<()>();
    let (started_tx, started) = mpsc::channel::<()>();
    let busy = handle.spawn_compute(move || {
        started_tx.send(()).unwrap();
        wait.recv().unwrap();
    });
    started.recv().unwrap();
    let queued = handle.spawn_compute(|| 1);
    drop(rt);
    // Work sent after the runtime is gone is cancelled at once too.
    let late = handle.spawn_blocking(|| 2);
    release.send(()).unwrap();
    giong::block_on(async move {
        assert!(queued.await.unwrap_err().is_cancelled());
        assert!(late.await.unwrap_err().is_cancelled());
        // The closure that had started ran to its end.
        busy.await.unwrap();
    });
}

#[test]
#[should_panic(expected = "GIONG-E0011")]
fn spawn_blocking_outside_a_runtime_panics_with_a_code() {
    drop(giong::spawn_blocking(|| ()));
}

/// A value whose destructor panics.
struct PanicsWhenDropped;

/// What [`PanicsWhenDropped`] panics with.
const EXPECTED_PANIC: &str = "dropped (expected by the test)";

impl Drop for PanicsWhenDropped {
    fn drop(&mut self) {
        panic!("{EXPECTED_PANIC}");
    }
}

/// A value whose destructor panics with one whose destructor panics too.
struct PanicsTwice;

impl Drop for PanicsTwice {
    fn drop(&mut self) {
        std::panic::panic_any(PanicsWhenDropped);
    }
}

/// Leaves the panics of these two unprinted, and passes every
/// other panic to the hook that was there before. Printed, each one wrote
/// a symbolized backtrace (CI sets `RUST_BACKTRACE`), one thread at a time:
/// about 0.6 s each under ThreadSanitizer on macOS, and the eight of
/// `a_panic_after_the_closure_does_not_cost_the_lane_a_thread` kept the
/// lane's threads unwinding past the test's 10 s wait (#979).
fn quiet_expected_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = info.payload();
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied());
            if message != Some(EXPECTED_PANIC) && !payload.is::<PanicsWhenDropped>() {
                before(info);
            }
        }));
    });
}

#[test]
fn a_panic_after_the_closure_does_not_cost_the_lane_a_thread() {
    // With its handle dropped, a closure's value is dropped on the lane
    // thread, outside the closure's own catch. A thread that unwound there
    // stayed counted as busy: with a limit of two threads, two such values
    // left a lane that never ran a closure again.
    drop_on_the_lanes(|| PanicsWhenDropped);
}

#[test]
fn a_panic_that_carries_another_does_not_cost_the_lane_a_thread() {
    // As above: what the panic of such a value carries was dropped outside
    // any catch.
    drop_on_the_lanes(|| PanicsTwice);
}

/// Has four values of each lane dropped on its two threads, and then a
/// closure run.
fn drop_on_the_lanes<T: Send + 'static>(value: fn() -> T) {
    quiet_expected_panics();
    giong::Builder::new()
        .workers(1)
        .max_blocking_threads(2)
        .compute_threads(2)
        .block_on(async {
            // The closures make their values only once every handle is
            // gone, so that no value is dropped by its handle instead.
            let go = Arc::new(AtomicBool::new(false));
            let after_go = |go: &Arc<AtomicBool>| {
                let go = go.clone();
                move || {
                    while !go.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    value()
                }
            };
            for _ in 0..4 {
                drop(giong::spawn_blocking(after_go(&go)));
                drop(giong::spawn_compute(after_go(&go)));
            }
            go.store(true, Ordering::Release);
            let blocking =
                giong::time::timeout(Duration::from_secs(10), giong::spawn_blocking(|| 7));
            assert_eq!(blocking.await.expect("the blocking lane hung").unwrap(), 7);
            let compute = giong::time::timeout(Duration::from_secs(10), giong::spawn_compute(|| 8));
            assert_eq!(compute.await.expect("the compute lane hung").unwrap(), 8);
            let stats = giong::handle().lane_stats();
            assert!(stats.blocking.threads <= 2, "{stats:?}");
            assert!(stats.compute.threads <= 2, "{stats:?}");
        })
        .unwrap();
}
