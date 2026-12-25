//! Cross-thread wake-ups of a task that waits on lock-free state.
//!
//! A thread outside the runtime publishes an event with a plain atomic store
//! and then wakes the task; the poll that follows must see the event. Until
//! 0.3 the executor cleared a task's "queued" flag with a plain store, and
//! about 70 in a million of these wake-ups were lost on x86: the task slept
//! forever. `src/notify.rs` has the loom model; this is the same race on real
//! hardware. It takes about 10 seconds, so it is not part of the default run:
//!
//! ```text
//! cargo test --release --test wake -- --ignored
//! ```

use std::future::poll_fn;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

const ITERATIONS: u64 = 300_000;

/// Where the task that is woken waits.
#[derive(Clone, Copy, PartialEq)]
enum In {
    /// In a future of its own.
    Task,
    /// In the body of a [`giong::task::Scope`] with a child: the scope has
    /// a waker, and a flag, for each of the two.
    ScopeBody,
    /// In that child.
    ScopeChild,
}

fn race(spin: bool, place: In) -> u64 {
    let event = Arc::new(AtomicU64::new(0));
    let seen = Arc::new(AtomicU64::new(0));
    let slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));

    let waker_thread = {
        let (event, seen, slot) = (event.clone(), seen.clone(), slot.clone());
        std::thread::spawn(move || {
            let waker = loop {
                if let Some(waker) = slot.lock().unwrap().clone() {
                    break waker;
                }
                std::thread::yield_now();
            };
            let (mut lost, mut late) = (0, 0);
            let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
            for i in 1..=ITERATIONS {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                // A first wake-up gets the task polled; the event lands at a
                // random moment during that poll.
                waker.wake_by_ref();
                for _ in 0..rng % 2000 {
                    std::hint::spin_loop();
                }
                event.store(i, Ordering::Release);
                waker.wake_by_ref();
                let start = Instant::now();
                while seen.load(Ordering::Acquire) < i {
                    if start.elapsed() > Duration::from_millis(200) {
                        // Slow, or lost? Nothing else wakes the task, so a
                        // lost wake-up never arrives by itself; a thread the
                        // machine did not run for a while (seen on CI's
                        // virtual Macs) does, a moment later.
                        while seen.load(Ordering::Acquire) < i
                            && start.elapsed() < Duration::from_secs(5)
                        {
                            std::thread::yield_now();
                        }
                        if seen.load(Ordering::Acquire) >= i {
                            late += 1;
                            eprintln!(
                                "iteration {i}: the poll came after {:?}, without another \
                                 wake-up (a stall, not a lost wake-up)",
                                start.elapsed()
                            );
                            break;
                        }
                        lost += 1;
                        eprintln!("iteration {i}: wake-up lost");
                        // Recover, so one lost wake-up does not hang the test.
                        waker.wake_by_ref();
                        while seen.load(Ordering::Acquire) < i {
                            std::hint::spin_loop();
                        }
                        break;
                    }
                    std::hint::spin_loop();
                }
            }
            if late > 0 {
                eprintln!("{late} late polls, every one without another wake-up");
            }
            lost
        })
    };

    let mut builder = giong::Builder::new().workers(1);
    if spin {
        builder = builder.spin_before_park(Duration::from_micros(50));
    }
    builder
        .block_on(async move {
            let mut registered = false;
            let waits = poll_fn(move |cx| {
                if !registered {
                    registered = true;
                    *slot.lock().unwrap() = Some(cx.waker().clone());
                }
                // No lock in the poll: a locked instruction here would hide
                // the race on x86.
                let now = event.load(Ordering::Acquire);
                if now > seen.load(Ordering::Relaxed) {
                    seen.store(now, Ordering::Release);
                }
                if now == ITERATIONS {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            if place == In::Task {
                return waits.await;
            }
            let scope = giong::task::Scope::new();
            if place == In::ScopeChild {
                drop(scope.spawn(async {
                    waits.await;
                    Ok(())
                }));
                scope.run(async { Ok(()) }).await.unwrap();
            } else {
                drop(scope.spawn(std::future::pending::<std::io::Result<()>>()));
                let body = async {
                    waits.await;
                    scope.cancel();
                    Ok(())
                };
                let _: Result<(), _> = scope.run(body).await;
            }
        })
        .unwrap();
    waker_thread.join().unwrap()
}

#[test]
#[ignore = "takes about 10 seconds; run with --ignored"]
fn no_wake_up_is_lost_while_parked() {
    assert_eq!(race(false, In::Task), 0, "wake-ups lost");
}

#[test]
#[ignore = "takes about 10 seconds; run with --ignored"]
fn no_wake_up_is_lost_while_spinning() {
    assert_eq!(race(true, In::Task), 0, "wake-ups lost");
}

#[test]
#[ignore = "takes about 10 seconds; run with --ignored"]
fn no_wake_up_of_a_scope_body_is_lost() {
    assert_eq!(race(true, In::ScopeBody), 0, "wake-ups lost");
}

#[test]
#[ignore = "takes about 10 seconds; run with --ignored"]
fn no_wake_up_of_a_scope_child_is_lost() {
    assert_eq!(race(true, In::ScopeChild), 0, "wake-ups lost");
}

/// A job for any worker, queued at a random moment while the only worker is
/// about to go to sleep: either the worker sees the job, or whoever queued it
/// sees the worker asleep and wakes it.
#[test]
#[cfg_attr(miri, ignore = "a race on real hardware")]
fn no_balanced_job_is_lost_while_parking() {
    let (tx, rx) = std::sync::mpsc::channel::<giong::Handle>();
    let queue = std::thread::spawn(move || {
        let handle = rx.recv().unwrap();
        let seen = Arc::new(AtomicU64::new(0));
        let mut lost = None;
        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        // Without the look before the park, a job is lost within the first
        // hundred.
        let begun = Instant::now();
        for i in 1..=20_000 {
            if begun.elapsed() > Duration::from_secs(5) {
                eprintln!("a slow machine: {i} jobs");
                break;
            }
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            for _ in 0..rng % 2000 {
                std::hint::spin_loop();
            }
            let ran = seen.clone();
            let _job = handle.spawn_balanced(move || {
                ran.store(i, Ordering::Release);
                async {}
            });
            let start = Instant::now();
            while seen.load(Ordering::Acquire) < i && start.elapsed() < Duration::from_secs(20) {
                std::hint::spin_loop();
            }
            if seen.load(Ordering::Acquire) < i {
                lost = Some(i);
                break;
            }
        }
        handle.shutdown();
        lost
    });
    giong::Builder::new()
        .workers(1)
        .block_on(async move {
            tx.send(giong::handle()).unwrap();
            giong::shutdown_signal().await;
        })
        .unwrap();
    assert_eq!(queue.join().unwrap(), None, "a job was never run");
}
