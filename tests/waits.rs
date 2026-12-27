//! The wait guard (`Builder::wait_guard`): waits in `giong::sync` that do
//! not end are reported with the reason and the task that holds what is
//! waited for, and ordinary long waits are not.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use giong::observe::{Location, StuckWait, WaitCause, WaitKind};
use giong::sync::{mpsc, oneshot, Mutex, RwLock, Semaphore};
use giong::time::{sleep, timeout};
use giong::{Builder, Handle};

/// The guard's threshold: long enough that a busy machine does not make an
/// ordinary turn look like a stuck wait.
const AFTER: Duration = Duration::from_millis(200);
/// Only a test that has failed waits this long.
const LIMIT: Duration = Duration::from_secs(20);

/// Runs `main` on worker 0 of a runtime with a wait guard, and returns what
/// the guard reported.
fn guarded<F, Fut>(workers: usize, main: F) -> Vec<StuckWait>
where
    F: Fn(Handle) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let rt = Builder::new()
        .workers(workers)
        .wait_guard(AFTER)
        .build()
        .unwrap();
    let handle = rt.handle();
    let inside = handle.clone();
    let main = Arc::new(main);
    rt.run(move |w| {
        let (main, handle) = (main.clone(), inside.clone());
        async move {
            if w == 0 {
                main(handle.clone()).await;
                handle.shutdown();
            } else {
                giong::shutdown_signal().await;
            }
        }
    })
    .unwrap();
    handle.stuck_waits()
}

/// Waits until the guard gives `cause` as the reason of its last report, and
/// returns the report. A machine that stops for a moment can make it say
/// first that a lock is held for long, which it is.
async fn reported(handle: &Handle, cause: WaitCause) -> StuckWait {
    let start = Instant::now();
    loop {
        let waits = handle.stuck_waits();
        if let Some(wait) = waits.last().filter(|w| w.cause == cause) {
            return wait.clone();
        }
        assert!(start.elapsed() < LIMIT, "not {cause:?}: {waits:#?}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// [`reported`], once the report names who has the lock: on a slow machine
/// that is not yet sure when the first line is written.
async fn named(handle: &Handle, cause: WaitCause) -> StuckWait {
    let start = Instant::now();
    loop {
        let wait = reported(handle, cause).await;
        if wait.holder.is_some() {
            return wait;
        }
        assert!(start.elapsed() < LIMIT, "names nobody: {wait:#?}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// `n` of the guard's looks at a stuck wait.
async fn looks(n: u32) {
    sleep(AFTER / 4 * n).await;
}

fn line_of(task: Option<Location>) -> u32 {
    let task = task.expect("the task is named");
    assert!(task.file().ends_with("waits.rs"), "{task}");
    task.line()
}

/// Polls `fut` once and leaves it waiting.
async fn start<F: Future + Unpin>(fut: &mut F) {
    let done = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx).is_ready())
    })
    .await;
    assert!(!done, "it had nothing to wait for");
}

/// Runs `other` while the same task keeps polling `wait`, which does not end:
/// the guard is sure who has a mutex once a wait for it was polled again.
async fn while_polling<F: Future + Unpin, T>(wait: &mut F, other: impl Future<Output = T>) -> T {
    let mut other = std::pin::pin!(other);
    std::future::poll_fn(|cx| {
        let wait = std::pin::Pin::new(&mut *wait).poll(cx);
        assert!(wait.is_pending(), "it had nothing to wait for");
        other.as_mut().poll(cx)
    })
    .await
}

/// The example of Oxide's RFD 609: the lock is handed to a future that its
/// task keeps while it waits for the same lock elsewhere.
#[test]
fn a_lock_handed_to_a_future_nobody_polls_is_reported() {
    let waits = guarded(1, |handle| async move {
        let lock = Arc::new(Mutex::new(String::from("v1")));
        let guard = lock.clone().lock_owned().await;
        let theirs = lock.clone();
        let (line, task) = (
            line!() + 1,
            giong::spawn(async move {
                let mut first = Box::pin(theirs.lock());
                start(&mut first).await;
                // The other arm of a `select!`: `first` is kept, not polled.
                assert!(timeout(LIMIT, theirs.lock()).await.is_err());
            }),
        );
        giong::yield_now().await;
        drop(guard);
        let wait = reported(&handle, WaitCause::NotPolled).await;
        assert_eq!(wait.on, WaitKind::Mutex);
        assert!(wait.value.unwrap().ends_with("String"), "{wait:?}");
        assert_eq!(line_of(wait.task), line);
        let holder = wait.holder.expect("the grant names its task");
        assert!(holder.same_task);
        assert_eq!(line_of(holder.task), line);
        assert!(wait.waited >= AFTER);
        task.abort();
        assert!(lock.try_lock().is_ok(), "the lock is free again");
    });
    assert_eq!(waits.len(), 1, "one report for one stuck lock: {waits:#?}");
    assert!(waits[0].ended);
}

/// The incident behind the RFD: a bounded channel of one slot, given to a
/// send that is kept and not polled.
#[test]
fn a_channel_slot_given_to_a_send_nobody_polls_is_reported() {
    let waits = guarded(2, |handle| async move {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();
        let kept = tx.clone();
        let (go, went) = oneshot::channel::<()>();
        let holder = line!() + 1;
        let first = giong::spawn(async move {
            let mut send = Box::pin(kept.send(1));
            start(&mut send).await;
            let _ = went.await;
            drop(send);
        });
        giong::yield_now().await;
        let waiter = line!() + 1;
        let second = giong::spawn(async move { tx.send(2).await });
        giong::yield_now().await;
        assert_eq!(rx.recv().await, Some(0));
        // The channel is empty and a sender waits for room, for ever.
        let wait = reported(&handle, WaitCause::NotPolled).await;
        assert_eq!(wait.on, WaitKind::Send);
        assert_eq!(line_of(wait.task), waiter);
        let held = wait.holder.expect("the grant names its task");
        assert!(!held.same_task);
        assert_eq!(line_of(held.task), holder);
        go.send(()).unwrap();
        first.await.unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(rx.recv().await, Some(2));
    });
    assert_eq!(waits.len(), 1, "{waits:#?}");
    assert!(waits[0].ended);
}

#[test]
fn a_semaphore_permit_nobody_takes_is_reported() {
    guarded(1, |handle| async move {
        let sem = Arc::new(Semaphore::new(0));
        let mut first = Box::pin(sem.acquire());
        start(&mut first).await;
        let theirs = sem.clone();
        let second = giong::spawn(async move { theirs.acquire().await.map(|p| p.forget()) });
        giong::yield_now().await;
        sem.add_permits(1);
        let wait = reported(&handle, WaitCause::NotPolled).await;
        assert_eq!(wait.on, WaitKind::Semaphore);
        drop(first);
        second.await.unwrap().unwrap();
    });
}

/// Two tasks on two workers take two locks in opposite orders.
#[test]
fn locks_taken_in_opposite_orders_are_reported_as_a_circle() {
    let locks = Arc::new((Mutex::new(1u8), Mutex::new(2u16)));
    let waits = guarded(2, move |handle| {
        let locks = locks.clone();
        async move {
            let (a, b) = (oneshot::channel::<()>(), oneshot::channel::<()>());
            let theirs = locks.clone();
            let one = giong::spawn(async move {
                let _a = theirs.0.lock().await;
                a.0.send(()).unwrap();
                b.1.await.unwrap();
                let _b = theirs.1.lock().await;
            });
            let theirs = locks.clone();
            let two = handle.spawn_on(1, move || async move {
                let _b = theirs.1.lock().await;
                b.0.send(()).unwrap();
                a.1.await.unwrap();
                let _a = theirs.0.lock().await;
            });
            let start = Instant::now();
            // One may be reported as held for long before the other waits.
            let circles = |waits: &[StuckWait]| {
                let circles = waits.iter().filter(|w| w.cause == WaitCause::Circle);
                circles.count()
            };
            while circles(&handle.stuck_waits()) < 2 {
                assert!(start.elapsed() < LIMIT, "{:#?}", handle.stuck_waits());
                looks(1).await;
            }
            one.abort();
            two.await.unwrap();
        }
    });
    for wait in &waits {
        assert_eq!(wait.cause, WaitCause::Circle, "{wait:?}");
        let holder = wait.holder.as_ref().unwrap();
        assert_ne!(holder.worker, wait.worker, "{wait:?}");
        assert_ne!(line_of(holder.task), line_of(wait.task));
    }
    assert_eq!(waits.len(), 2, "one for each lock: {waits:#?}");
}

#[test]
fn a_lock_taken_twice_by_one_task_is_reported() {
    guarded(1, |handle| async move {
        let line = line!() + 1;
        let task = giong::spawn(async {
            let lock = Mutex::new(());
            let _guard = lock.lock().await;
            let _again = lock.lock().await;
        });
        let wait = reported(&handle, WaitCause::OwnTask).await;
        assert_eq!(line_of(wait.task), line);
        assert!(wait.holder.unwrap().same_task);
        task.abort();
    });
}

/// The guard wakes who waits for a mutex, to read again who has it. A waker
/// that panics then does not end the guard.
#[test]
fn a_waker_that_panics_does_not_end_the_guard() {
    struct Panics;
    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("this waker panics");
        }
    }
    guarded(1, |handle| async move {
        let lock = Mutex::new(());
        let _guard = lock.lock().await;
        let mut again = Box::pin(lock.lock());
        let waker = Waker::from(Arc::new(Panics));
        let polled = again.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
        // Not polled again, so the guard is not sure who has it.
        reported(&handle, WaitCause::Held).await;
    });
}

/// The holder took a free lock and waits for something that is no lock:
/// its worker is asked for its name.
#[test]
fn a_lock_held_across_a_long_await_names_its_holder() {
    guarded(2, |handle| async move {
        let lock = Arc::new(Mutex::new(0u32));
        let (go, went) = oneshot::channel::<()>();
        let (got, gone) = oneshot::channel::<()>();
        let theirs = lock.clone();
        let line = line!() + 1;
        let task = handle.spawn_on(1, move || async move {
            let _guard = theirs.lock().await;
            got.send(()).unwrap();
            let _ = went.await;
        });
        gone.await.unwrap();
        let mine = lock.clone();
        let waiter = giong::spawn(async move { *mine.lock().await });
        // A worker that is held up says later which task it is.
        let start = Instant::now();
        let holder = loop {
            let holder = named(&handle, WaitCause::Held).await.holder.unwrap();
            if holder.task.is_some() || start.elapsed() > LIMIT {
                break holder;
            }
            looks(1).await;
        };
        assert_eq!((holder.worker, line_of(holder.task)), (1, line));
        go.send(()).unwrap();
        task.await.unwrap();
        waiter.await.unwrap();
    });
}

#[test]
fn a_writer_behind_a_reader_is_reported() {
    guarded(1, |handle| async move {
        let lock = Arc::new(RwLock::new(0u32));
        let reader = lock.read().await;
        let theirs = lock.clone();
        let writer = giong::spawn(async move { *theirs.write().await = 1 });
        let wait = reported(&handle, WaitCause::Held).await;
        assert_eq!(wait.on, WaitKind::RwLockWrite);
        assert_eq!(wait.value, Some("u32"));
        drop(reader);
        writer.await.unwrap();
    });
}

/// The guard of `lock_owned` can go to another task, so the task that took it
/// is not said to wait for itself.
#[test]
fn a_guard_given_away_is_not_the_waiting_tasks_own() {
    let waits = guarded(1, |handle| async move {
        let lock = Arc::new(Mutex::new(0u32));
        let (go, went) = oneshot::channel::<()>();
        let guard = lock.clone().lock_owned().await;
        let holder = giong::spawn(async move {
            let _ = went.await;
            drop(guard);
        });
        let mine = lock.clone();
        let mut wait = Box::pin(mine.lock());
        let report = while_polling(&mut wait, named(&handle, WaitCause::Held)).await;
        assert!(report.holder.unwrap().same_task, "it did take the lock");
        go.send(()).unwrap();
        holder.await.unwrap();
        drop(wait.await);
    });
    assert_eq!(waits.len(), 1, "{waits:#?}");
}

/// What `spawn_on` and `spawn_balanced` run to build a task belongs to no
/// task, whichever was polled last.
#[test]
fn a_lock_taken_while_a_task_is_built_is_not_the_last_polled_tasks() {
    static LOCKS: [Mutex<u32>; 2] = [Mutex::new(0), Mutex::new(0)];
    for (balanced, lock) in [false, true].into_iter().zip(&LOCKS) {
        let waits = guarded(1, move |handle| async move {
            let (go, went) = oneshot::channel::<()>();
            let build = move || {
                let guard = lock.try_lock().unwrap();
                async move {
                    let _ = went.await;
                    drop(guard);
                }
            };
            let holder = if balanced {
                handle.spawn_balanced(build)
            } else {
                handle.spawn_on(0, build)
            };
            while lock.try_lock().is_ok() {
                sleep(AFTER / 10).await;
            }
            let mut wait = Box::pin(lock.lock());
            while_polling(&mut wait, reported(&handle, WaitCause::Held)).await;
            // Time to say something worse.
            while_polling(&mut wait, looks(4)).await;
            go.send(()).unwrap();
            holder.await.unwrap();
            drop(wait.await);
        });
        assert_eq!(waits.len(), 1, "{waits:#?}");
        assert_eq!(waits[0].cause, WaitCause::Held, "{waits:#?}");
    }
}

/// A future that is leaked while it waits never says that it is gone, and
/// the lock it waited for may go before the guard next looks.
#[test]
fn a_leaked_wait_does_not_outlive_its_lock_in_the_guard() {
    guarded(1, |_| async move {
        // Large, so that its memory goes back to the system at once.
        let lock = Box::new(Mutex::new([0u8; 1 << 18]));
        let guard = lock.lock().await;
        let mut wait = Box::pin(lock.lock());
        start(&mut wait).await;
        std::mem::forget(wait);
        drop(guard);
        drop(lock);
        looks(8).await;
    });
}

/// A lock handed to a task on another runtime, whose worker is held up: the
/// guard cannot tell whether that task still looks, and does not say so.
#[test]
fn a_lock_handed_to_another_runtime_is_not_called_unpolled() {
    let waits = guarded(1, |handle| async move {
        let lock = Arc::new(Mutex::new(0u32));
        let guard = lock.clone().lock_owned().await;
        let theirs = lock.clone();
        let (queued, is_queued) = oneshot::channel::<()>();
        let (go, went) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            giong::block_on(async move {
                let mut wait = Box::pin(theirs.lock());
                start(&mut wait).await;
                queued.send(()).unwrap();
                // Blocks its worker, on purpose.
                let _ = went.recv();
                drop(wait.await);
            });
        });
        is_queued.await.unwrap();
        let mine = lock.clone();
        let mut wait = Box::pin(mine.lock());
        start(&mut wait).await;
        drop(guard);
        let report = reported(&handle, WaitCause::Held).await;
        // Unless the machine stopped before the lock was handed on.
        assert!(report.holder.map_or(true, |h| h.same_task));
        looks(4).await;
        go.send(()).unwrap();
        drop(wait.await);
        other.join().unwrap();
    });
    assert_eq!(waits.len(), 1, "{waits:#?}");
    assert_eq!(waits[0].cause, WaitCause::Held, "{waits:#?}");
}

/// A future that began to wait in one task is polled by another, whose worker
/// is held up when the lock comes: that task is late, and will look.
#[test]
fn a_wait_that_moved_to_another_task_is_that_tasks() {
    let waits = guarded(2, |handle| async move {
        let lock = Arc::new(Mutex::new(0u32));
        let guard = lock.clone().lock_owned().await;
        let mut moving = Box::pin(lock.clone().lock_owned());
        start(&mut moving).await;
        let (go, went) = std::sync::mpsc::channel::<()>();
        let (blocks, blocked) = oneshot::channel::<()>();
        let moved = handle.spawn_on(1, move || async move {
            start(&mut moving).await;
            blocks.send(()).unwrap();
            // Blocks its worker, on purpose.
            let _ = went.recv();
            drop(moving.await);
        });
        blocked.await.unwrap();
        let mine = lock.clone();
        let mut wait = Box::pin(mine.lock());
        start(&mut wait).await;
        drop(guard);
        looks(12).await;
        go.send(()).unwrap();
        moved.await.unwrap();
        drop(wait.await);
    });
    // The lock may be called held for long, if the machine stopped before it
    // was handed on, and busy, if the guard looks while the moved wait has it.
    assert!(
        waits
            .iter()
            .all(|w| matches!(w.cause, WaitCause::Held | WaitCause::Busy)),
        "{waits:#?}"
    );
}

/// The task that waits for its own lock is not the first in the queue.
#[test]
fn a_task_behind_others_in_the_queue_for_its_own_lock_is_reported() {
    let waits = guarded(1, |handle| async move {
        let lock = Arc::new(Mutex::new(0u32));
        let theirs = lock.clone();
        let holder = line!() + 1;
        let task = giong::spawn(async move {
            let _guard = theirs.lock().await;
            // Lets the other task queue first.
            giong::yield_now().await;
            giong::yield_now().await;
            let _again = theirs.lock().await;
        });
        giong::yield_now().await;
        let mine = lock.clone();
        let other = giong::spawn(async move { drop(mine.lock().await) });
        let wait = reported(&handle, WaitCause::OwnTask).await;
        assert_eq!(line_of(wait.task), holder);
        assert_eq!(wait.waiters, 2);
        assert!(wait.holder.unwrap().same_task);
        task.abort();
        other.await.unwrap();
    });
    assert_eq!(waits.len(), 1, "{waits:#?}");
}

/// Threads that are no workers' are not one task: that one holds a lock and
/// another waits closes no circle.
#[test]
fn two_plain_threads_close_no_circle() {
    let waits = guarded(1, |handle| async move {
        let locks: &'static [Mutex<u32>; 2] = Box::leak(Box::default());
        let (go, went) = std::sync::mpsc::channel::<()>();
        let (ready, is_ready) = oneshot::channel::<()>();
        let holder = std::thread::spawn(move || {
            let guard = locks[0].try_lock().unwrap();
            ready.send(()).unwrap();
            let _ = went.recv();
            drop(guard);
        });
        is_ready.await.unwrap();
        let one = locks[1].lock().await;
        let (queued, is_queued) = oneshot::channel::<()>();
        let waiter = std::thread::spawn(move || {
            struct Unpark(std::thread::Thread);
            impl std::task::Wake for Unpark {
                fn wake(self: Arc<Self>) {
                    self.0.unpark();
                }
            }
            let waker = Arc::new(Unpark(std::thread::current())).into();
            let mut cx = std::task::Context::from_waker(&waker);
            let mut wait = Box::pin(locks[1].lock());
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            queued.send(()).unwrap();
            while wait.as_mut().poll(&mut cx).is_pending() {
                std::thread::park();
            }
        });
        is_queued.await.unwrap();
        let mut wait = Box::pin(locks[0].lock());
        start(&mut wait).await;
        let report = reported(&handle, WaitCause::Held).await;
        assert_eq!(report.holder, None);
        looks(4).await;
        go.send(()).unwrap();
        drop(wait.await);
        drop(one);
        holder.join().unwrap();
        waiter.join().unwrap();
    });
    assert!(
        waits.iter().all(|w| w.cause == WaitCause::Held),
        "{waits:#?}"
    );
}

/// A worker without a guard does not say which of its tasks takes a lock:
/// they are not taken for one task that closes a circle.
#[test]
fn two_tasks_of_a_worker_without_a_guard_close_no_circle() {
    let waits = guarded(1, |handle| async move {
        // `mine` holds locks[0] and waits for [1]; `next` holds [1] and waits
        // for [2]; there one task holds [2] and another waits for [0].
        let locks: &'static [Mutex<u32>; 3] = Box::leak(Box::default());
        let (ready, is_ready) = oneshot::channel::<()>();
        let (go, went) = oneshot::channel::<()>();
        let mine = locks[0].lock().await;
        let other = std::thread::spawn(move || {
            giong::block_on(async move {
                let two = locks[2].lock().await;
                let waiter = giong::spawn(async { drop(locks[0].lock().await) });
                giong::yield_now().await;
                ready.send(()).unwrap();
                let _ = went.await;
                drop(two);
                waiter.await.unwrap();
            });
        });
        is_ready.await.unwrap();
        let next = giong::spawn(async {
            let _one = locks[1].lock().await;
            drop(locks[2].lock().await);
        });
        giong::yield_now().await;
        let mut wait = Box::pin(locks[1].lock());
        start(&mut wait).await;
        reported(&handle, WaitCause::Held).await;
        looks(4).await;
        go.send(()).unwrap();
        next.await.unwrap();
        drop(wait.await);
        drop(mine);
        other.join().unwrap();
    });
    assert!(
        waits.iter().all(|w| w.cause == WaitCause::Held),
        "{waits:#?}"
    );
}

/// Idle workers wait for a permit or for room for as long as it takes, and
/// a lock that is slow but short of the threshold is nobody's business.
#[test]
fn ordinary_waits_are_not_reported() {
    let waits = guarded(1, |_| async move {
        let sem = Arc::new(Semaphore::new(0));
        let theirs = sem.clone();
        let idle = giong::spawn(async move { theirs.acquire().await.map(|p| p.forget()) });
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();
        let sender = giong::spawn(async move { tx.send(1).await });
        looks(12).await;
        sem.add_permits(1);
        idle.await.unwrap().unwrap();
        assert_eq!(rx.recv().await, Some(0));
        assert_eq!(rx.recv().await, Some(1));
        sender.await.unwrap().unwrap();
    });
    assert!(waits.is_empty(), "{waits:#?}");
}

/// Waits that end in every way there is, with the guard looking on: entries
/// leave with their waits (a stale one would be read after its future went).
#[test]
fn a_busy_lock_with_waits_given_up_ends_clean() {
    let waits = guarded(2, |handle| async move {
        let lock = Arc::new(Mutex::new(0u64));
        let mut tasks = Vec::new();
        let (many, rounds) = if cfg!(miri) { (8, 6) } else { (100, 30) };
        for i in 0..many {
            let lock = lock.clone();
            tasks.push(handle.spawn_on(i % 2, move || async move {
                for n in 0..rounds {
                    if (n as usize + i) % 3 == 0 {
                        // Given up while queued, or just when it is served.
                        let _ = timeout(Duration::from_micros(n), lock.lock()).await;
                    } else {
                        *lock.lock().await += 1;
                        giong::yield_now().await;
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert!(lock.try_lock().is_ok());
    });
    // A crowded machine may make the queue slow; it is never stuck.
    for wait in &waits {
        assert!(wait.ended, "{wait:?}");
        assert!(
            matches!(wait.cause, WaitCause::Busy | WaitCause::Held),
            "{wait:?}"
        );
    }
}

/// More tasks want a lock than it can serve in time, and none keeps it long.
#[test]
#[cfg_attr(
    miri,
    ignore = "too slow: a lock changes hands in 90 ms there, which is held for long"
)]
fn a_lock_with_a_long_queue_is_reported_as_busy() {
    guarded(1, |handle| async move {
        let lock = Arc::new(Mutex::new(0u32));
        // A machine that stops for a moment makes a round say that the lock
        // is held for long, which it was.
        for _ in 0..20 {
            let tasks: Vec<_> = (0..100)
                .map(|_| {
                    let lock = lock.clone();
                    giong::spawn(async move {
                        let _guard = lock.lock().await;
                        sleep(AFTER / 50).await;
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
            let start = Instant::now();
            while handle.stuck_waits().iter().any(|w| !w.ended) {
                assert!(start.elapsed() < LIMIT, "{:#?}", handle.stuck_waits());
                looks(1).await;
            }
            let waits = handle.stuck_waits();
            if waits.iter().any(|w| w.cause == WaitCause::Busy) {
                return;
            }
        }
        panic!("never busy: {:#?}", handle.stuck_waits());
    });
}

/// The receiver goes while a send that nobody polls has its slot and another
/// waits behind it: nobody waits for room there any more.
#[test]
fn sends_to_a_receiver_that_is_gone_are_not_reported() {
    let waits = guarded(1, |_| async move {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();
        let mut first = Box::pin(tx.send(1));
        start(&mut first).await;
        let mut second = Box::pin(tx.send(2));
        start(&mut second).await;
        assert_eq!(rx.recv().await, Some(0));
        drop(rx);
        looks(12).await;
        assert!(second.await.is_err());
    });
    assert!(waits.is_empty(), "{waits:#?}");
}

/// A send that began to wait in one task is polled by another, whose worker
/// is held up when room comes: that task is late, and will look.
#[test]
fn a_send_that_moved_to_another_task_is_that_tasks() {
    let waits = guarded(2, |handle| async move {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();
        let theirs = tx.clone();
        let mut moving = Box::pin(async move { theirs.send(1).await });
        start(&mut moving).await;
        let (go, went) = std::sync::mpsc::channel::<()>();
        let (blocks, blocked) = oneshot::channel::<()>();
        let moved = handle.spawn_on(1, move || async move {
            start(&mut moving).await;
            blocks.send(()).unwrap();
            // Blocks its worker, on purpose.
            let _ = went.recv();
            moving.await.unwrap();
        });
        blocked.await.unwrap();
        let mut second = Box::pin(tx.send(2));
        start(&mut second).await;
        assert_eq!(rx.recv().await, Some(0));
        looks(12).await;
        go.send(()).unwrap();
        moved.await.unwrap();
        assert_eq!(rx.recv().await, Some(1));
        second.await.unwrap();
    });
    assert!(waits.is_empty(), "{waits:#?}");
}
