//! The wait guard (`Builder::wait_guard`): waits in `giong::sync` that do
//! not end are reported with the reason and the task that holds what is
//! waited for, and ordinary long waits are not.

use std::future::Future;
use std::sync::Arc;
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

/// Waits until the guard has reported something, and returns it.
async fn reported(handle: &Handle) -> StuckWait {
    let start = Instant::now();
    loop {
        if let Some(wait) = handle.stuck_waits().pop() {
            return wait;
        }
        assert!(start.elapsed() < LIMIT, "nothing was reported");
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
        let wait = reported(&handle).await;
        assert_eq!(wait.cause, WaitCause::NotPolled, "{wait:?}");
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
        let wait = reported(&handle).await;
        assert_eq!(wait.cause, WaitCause::NotPolled, "{wait:?}");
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
        let wait = reported(&handle).await;
        assert_eq!(wait.cause, WaitCause::NotPolled, "{wait:?}");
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
            while handle.stuck_waits().len() < 2 {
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
        let lock = Mutex::new(());
        let _guard = lock.lock().await;
        let again = async { timeout(LIMIT, lock.lock()).await.is_err() };
        let mut again = Box::pin(again);
        start(&mut again).await;
        let wait = reported(&handle).await;
        assert_eq!(wait.cause, WaitCause::OwnTask, "{wait:?}");
        assert!(wait.holder.unwrap().same_task);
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
        let wait = reported(&handle).await;
        assert_eq!(wait.cause, WaitCause::Held, "{wait:?}");
        let holder = wait.holder.unwrap();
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
        let wait = reported(&handle).await;
        assert_eq!(
            (wait.on, wait.cause),
            (WaitKind::RwLockWrite, WaitCause::Held)
        );
        assert_eq!(wait.value, Some("u32"));
        drop(reader);
        writer.await.unwrap();
    });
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
