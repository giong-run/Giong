//! `sync::Mutex`, `RwLock`, `Semaphore`, `Notify`, `watch`, `broadcast` and
//! `time::interval`: on one worker, across workers and from plain threads,
//! including waits that are cancelled at every point.

use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use giong::sync::{broadcast, watch, Mutex, Notify, RwLock, Semaphore, TryAcquireError};
use giong::time::{interval, interval_at, sleep, timeout, Interval, MissedTickBehavior};

/// Long enough that only a lost wake-up runs into it.
const HANG: Duration = Duration::from_secs(20);

/// Polls `fut` once with a waker that does nothing.
fn poll_once<F: Future + ?Sized>(fut: Pin<&mut F>) -> Poll<F::Output> {
    fut.poll(&mut Context::from_waker(Waker::noop()))
}

/// Counts its live instances, to check that nothing leaks.
#[derive(Debug)]
struct Tracked(Arc<AtomicUsize>);

impl Tracked {
    fn new(live: &Arc<AtomicUsize>) -> Self {
        live.fetch_add(1, Ordering::SeqCst);
        Self(live.clone())
    }
}

impl Clone for Tracked {
    fn clone(&self) -> Self {
        Self::new(&self.0)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs `f(worker)` on every worker of a runtime with `workers` workers.
fn on_workers<F, Fut>(workers: usize, f: F)
where
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + 'static,
{
    giong::Builder::new()
        .workers(workers)
        .build()
        .unwrap()
        .run(f)
        .unwrap();
}

// -------------------------------------------------------------------- Mutex

#[test]
fn mutex_is_held_across_awaits_on_one_worker() {
    giong::block_on(async {
        let m = Arc::new(Mutex::new(0u64));
        let mut tasks = Vec::new();
        for _ in 0..50 {
            let m = m.clone();
            tasks.push(giong::spawn(async move {
                for _ in 0..20 {
                    let mut g = m.lock().await;
                    let v = *g;
                    giong::yield_now().await;
                    *g = v + 1;
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(*m.lock().await, 1000);
    });
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn mutex_excludes_across_workers_and_threads() {
    const WORKERS: usize = 4;
    const ROUNDS: u64 = 5_000;
    let m = Arc::new(Mutex::new((0u64, 0u64)));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let m = m.clone();
            std::thread::spawn(move || {
                giong::block_on(async move {
                    for _ in 0..ROUNDS {
                        let mut g = m.lock().await;
                        g.0 += 1;
                        g.1 += 1;
                    }
                })
            })
        })
        .collect();
    let m2 = m.clone();
    on_workers(WORKERS, move |_| {
        let m = m2.clone();
        async move {
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let m = m.clone();
                tasks.push(giong::spawn(async move {
                    for i in 0..ROUNDS / 4 {
                        let mut g = m.lock().await;
                        assert_eq!(g.0, g.1);
                        g.0 += 1;
                        if i % 7 == 0 {
                            giong::yield_now().await;
                        }
                        g.1 += 1;
                    }
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
        }
    });
    for t in threads {
        t.join().unwrap();
    }
    let total = ROUNDS * (WORKERS as u64 + 2);
    let g = m.try_lock().unwrap();
    assert_eq!(*g, (total, total));
}

#[test]
fn mutex_serves_waiters_in_order() {
    giong::block_on(async {
        let m = Arc::new(Mutex::new(Vec::new()));
        let held = m.lock().await;
        let mut tasks = Vec::new();
        for i in 0..10 {
            let m = m.clone();
            tasks.push(giong::spawn(async move {
                m.lock().await.push(i);
            }));
            // Let it queue before the next one.
            giong::yield_now().await;
        }
        drop(held);
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(*m.lock().await, (0..10).collect::<Vec<_>>());
    });
}

#[test]
fn try_lock_fails_while_held_or_while_someone_waits() {
    giong::block_on(async {
        let m = Mutex::new(1);
        let g = m.try_lock().unwrap();
        assert!(m.try_lock().is_err());
        let mut waiter = pin!(m.lock());
        assert!(poll_once(waiter.as_mut()).is_pending());
        drop(g);
        // The lock went straight to the waiter: no barging.
        assert!(m.try_lock().is_err());
        let g = match poll_once(waiter.as_mut()) {
            Poll::Ready(g) => g,
            Poll::Pending => panic!("the waiter was handed the lock"),
        };
        assert_eq!(*g, 1);
        drop(g);
        assert!(m.try_lock().is_ok());
    });
}

#[test]
fn a_cancelled_lock_leaves_the_queue_or_hands_the_lock_on() {
    giong::block_on(async {
        let m = Mutex::new(0);
        // Cancelled while queued.
        let g = m.lock().await;
        {
            let mut a = pin!(m.lock());
            assert!(poll_once(a.as_mut()).is_pending());
        }
        drop(g);
        assert!(m.try_lock().is_ok());

        // Cancelled after it was handed the lock, before it saw it: the lock
        // goes to the next waiter.
        let g = m.lock().await;
        let mut a = Box::pin(m.lock());
        let mut b = Box::pin(m.lock());
        assert!(poll_once(a.as_mut()).is_pending());
        assert!(poll_once(b.as_mut()).is_pending());
        drop(g); // handed to `a`
        drop(a); // ... which never looks
        match poll_once(b.as_mut()) {
            Poll::Ready(mut g) => *g += 1,
            Poll::Pending => panic!("the lock was not handed on"),
        }
        drop(b);
        assert_eq!(*m.try_lock().unwrap(), 1);
    });
}

#[test]
fn lock_owned_moves_into_a_task() {
    giong::block_on(async {
        let m = Arc::new(Mutex::new(String::new()));
        let g = m.clone().lock_owned().await;
        let t = giong::spawn(async move {
            let mut g = g;
            g.push_str("owned");
        });
        t.await.unwrap();
        assert_eq!(*m.lock().await, "owned");
        let mut m = Arc::try_unwrap(m).unwrap();
        m.get_mut().push('!');
        assert_eq!(m.into_inner(), "owned!");
    });
}

#[test]
fn mutex_in_a_static() {
    static COUNT: Mutex<u32> = Mutex::new(0);
    giong::block_on(async {
        *COUNT.lock().await += 2;
        assert_eq!(*COUNT.lock().await, 2);
    });
}

// ------------------------------------------------------------------- RwLock

#[test]
fn readers_share_and_a_writer_waits_for_them() {
    giong::block_on(async {
        let l = RwLock::new(5);
        let a = l.read().await;
        let b = l.try_read().unwrap();
        assert!(l.try_write().is_err());
        let mut w = pin!(l.write());
        assert!(poll_once(w.as_mut()).is_pending());
        // A waiting writer holds back later readers.
        assert!(l.try_read().is_err());
        drop(a);
        assert!(poll_once(w.as_mut()).is_pending());
        drop(b);
        match poll_once(w.as_mut()) {
            Poll::Ready(mut g) => *g = 6,
            Poll::Pending => panic!("the writer was not served"),
        }
        assert_eq!(*l.read().await, 6);
    });
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn rwlock_keeps_writes_whole_across_workers() {
    let l = Arc::new(RwLock::new((0u64, 0u64)));
    let reads = Arc::new(AtomicUsize::new(0));
    let (l2, reads2) = (l.clone(), reads.clone());
    on_workers(4, move |worker| {
        let (l, reads) = (l2.clone(), reads2.clone());
        async move {
            for i in 0..2_000u64 {
                if (i + worker as u64) % 4 == 0 {
                    let mut g = l.write().await;
                    g.0 += 1;
                    giong::yield_now().await;
                    g.1 += 1;
                } else {
                    let g = l.read().await;
                    assert_eq!(g.0, g.1, "a reader saw half a write");
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });
    let g = l.try_read().unwrap();
    assert_eq!(g.0, g.1);
    assert_eq!(g.0, 2_000);
    assert_eq!(reads.load(Ordering::Relaxed), 6_000);
}

// ---------------------------------------------------------------- Semaphore

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn semaphore_limits_how_many_run_at_once_across_workers() {
    const LIMIT: usize = 3;
    let sem = Arc::new(Semaphore::new(LIMIT));
    let inside = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (s2, i2, m2) = (sem.clone(), inside.clone(), most.clone());
    on_workers(4, move |_| {
        let (sem, inside, most) = (s2.clone(), i2.clone(), m2.clone());
        async move {
            let mut tasks = Vec::new();
            for _ in 0..20 {
                let (sem, inside, most) = (sem.clone(), inside.clone(), most.clone());
                tasks.push(giong::spawn(async move {
                    for _ in 0..50 {
                        let _p = sem.acquire().await.unwrap();
                        let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        giong::yield_now().await;
                        inside.fetch_sub(1, Ordering::SeqCst);
                    }
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
        }
    });
    assert!(most.load(Ordering::SeqCst) <= LIMIT);
    assert_eq!(sem.available_permits(), LIMIT);
}

#[test]
fn a_large_request_at_the_head_holds_back_smaller_ones() {
    giong::block_on(async {
        let sem = Semaphore::new(2);
        let held = sem.acquire_many(2).await.unwrap();
        let mut big = pin!(sem.acquire_many(2));
        assert!(poll_once(big.as_mut()).is_pending());
        let mut small = pin!(sem.acquire());
        assert!(poll_once(small.as_mut()).is_pending());
        drop(held);
        // Both permits go to the head; the small one keeps waiting.
        let big = match poll_once(big.as_mut()) {
            Poll::Ready(p) => p.unwrap(),
            Poll::Pending => panic!("the head was not served"),
        };
        assert_eq!(big.num_permits(), 2);
        assert!(poll_once(small.as_mut()).is_pending());
        drop(big);
        assert!(poll_once(small.as_mut()).is_ready());
    });
}

#[test]
fn acquiring_zero_permits_succeeds_at_once_even_behind_waiters() {
    giong::block_on(async {
        let sem = Semaphore::new(0);
        let mut waiting = pin!(sem.acquire());
        assert!(poll_once(waiting.as_mut()).is_pending());
        // As documented: `n == 0` succeeds at once, unless closed.
        let mut none = pin!(sem.acquire_many(0));
        match poll_once(none.as_mut()) {
            Poll::Ready(p) => assert_eq!(p.unwrap().num_permits(), 0),
            Poll::Pending => panic!("acquire_many(0) waited behind another request"),
        }
        sem.close();
        let mut closed = pin!(sem.acquire_many(0));
        assert!(matches!(poll_once(closed.as_mut()), Poll::Ready(Err(_))));
    });
}

#[test]
fn cancelling_the_head_lets_smaller_requests_through() {
    giong::block_on(async {
        let sem = Semaphore::new(1);
        let mut big = Box::pin(sem.acquire_many(2));
        assert!(poll_once(big.as_mut()).is_pending());
        let mut small = pin!(sem.acquire());
        assert!(poll_once(small.as_mut()).is_pending());
        drop(big);
        assert!(poll_once(small.as_mut()).is_ready());
    });
}

#[test]
fn a_cancelled_acquire_gives_back_what_it_was_handed() {
    giong::block_on(async {
        let sem = Semaphore::new(1);
        let p = sem.acquire().await.unwrap();
        let mut a = Box::pin(sem.acquire());
        assert!(poll_once(a.as_mut()).is_pending());
        drop(p); // handed to `a`
        assert_eq!(sem.available_permits(), 0);
        drop(a);
        assert_eq!(sem.available_permits(), 1);
        assert!(sem.try_acquire().is_ok());
    });
}

#[test]
fn closing_fails_every_waiting_and_later_acquire() {
    giong::block_on(async {
        let sem = Arc::new(Semaphore::new(0));
        let mut waiters = Vec::new();
        for _ in 0..40 {
            let sem = sem.clone();
            waiters.push(giong::spawn(async move { sem.acquire().await.is_err() }));
        }
        giong::yield_now().await;
        sem.close();
        for w in waiters {
            assert!(timeout(HANG, w).await.unwrap().unwrap());
        }
        assert!(sem.is_closed());
        assert_eq!(sem.try_acquire().unwrap_err(), TryAcquireError::Closed);
        assert!(sem.acquire().await.is_err());
        // Permits still come and go.
        sem.add_permits(2);
        assert_eq!(sem.available_permits(), 2);
    });
}

#[test]
fn forget_keeps_permits_and_add_permits_wakes_waiters() {
    giong::block_on(async {
        let sem = Arc::new(Semaphore::new(2));
        sem.acquire().await.unwrap().forget();
        assert_eq!(sem.available_permits(), 1);
        sem.clone().acquire_owned().await.unwrap().forget();
        assert_eq!(sem.available_permits(), 0);
        assert_eq!(sem.try_acquire().unwrap_err(), TryAcquireError::NoPermits);
        let s = sem.clone();
        let waiter = giong::spawn(async move { s.acquire_many(3).await.map(|p| p.num_permits()) });
        giong::yield_now().await;
        sem.add_permits(3);
        assert_eq!(timeout(HANG, waiter).await.unwrap().unwrap(), Ok(3));
        assert_eq!(sem.available_permits(), 3);
    });
}

#[test]
#[should_panic(expected = "MAX_PERMITS")]
fn adding_more_than_max_permits_panics() {
    let sem = Semaphore::new(Semaphore::MAX_PERMITS);
    sem.add_permits(1);
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn semaphore_with_waiters_on_other_threads_loses_no_wake_up() {
    giong::block_on(async {
        let sem = Arc::new(Semaphore::new(0));
        for _ in 0..500 {
            let s = sem.clone();
            let t = std::thread::spawn(move || s.add_permits(1));
            let p = timeout(HANG, sem.acquire()).await.unwrap().unwrap();
            p.forget();
            t.join().unwrap();
        }
    });
}

// ------------------------------------------------------------------- Notify

#[test]
fn notify_one_stores_one_permit() {
    giong::block_on(async {
        let n = Notify::new();
        n.notify_one();
        n.notify_one();
        n.notified().await;
        let mut second = pin!(n.notified());
        assert!(poll_once(second.as_mut()).is_pending());
        n.notify_one();
        assert!(poll_once(second.as_mut()).is_ready());
    });
}

#[test]
fn notify_waiters_wakes_futures_made_before_it_only() {
    giong::block_on(async {
        let n = Notify::new();
        let mut polled = pin!(n.notified());
        assert!(poll_once(polled.as_mut()).is_pending());
        let mut unpolled = pin!(n.notified());
        n.notify_waiters();
        let mut after = pin!(n.notified());
        assert!(poll_once(polled.as_mut()).is_ready());
        assert!(poll_once(unpolled.as_mut()).is_ready());
        assert!(poll_once(after.as_mut()).is_pending());
        // And it stored no permit.
        let mut later = pin!(n.notified());
        assert!(poll_once(later.as_mut()).is_pending());
    });
}

#[test]
fn notify_one_wakes_the_longest_waiter_and_a_dropped_one_passes_it_on() {
    giong::block_on(async {
        let n = Notify::new();
        let mut a = Box::pin(n.notified());
        let mut b = pin!(n.notified());
        assert!(poll_once(a.as_mut()).is_pending());
        assert!(poll_once(b.as_mut()).is_pending());
        n.notify_one(); // goes to `a`
        drop(a); // which never reports it
        assert!(poll_once(b.as_mut()).is_ready());
        // Dropped while queued: nothing is lost or stored.
        {
            let mut c = pin!(n.notified());
            assert!(poll_once(c.as_mut()).is_pending());
        }
        let mut d = pin!(n.notified());
        assert!(poll_once(d.as_mut()).is_pending());
    });
}

#[test]
fn notify_waiters_wakes_more_than_one_batch() {
    giong::block_on(async {
        let n = Arc::new(Notify::new());
        let woken = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..200 {
            let (n, woken) = (n.clone(), woken.clone());
            tasks.push(giong::spawn(async move {
                n.notified().await;
                woken.fetch_add(1, Ordering::SeqCst);
            }));
        }
        giong::yield_now().await;
        n.notify_waiters();
        for t in tasks {
            timeout(HANG, t).await.unwrap().unwrap();
        }
        assert_eq!(woken.load(Ordering::SeqCst), 200);
    });
}

/// One call may wake many, whose wakers are somebody else's code. The panic
/// of one came out of the call, a second one aborted the process, and those
/// behind it on a channel were never woken.
#[test]
fn wakers_that_panic_keep_nobody_else_waiting() {
    struct Panics;
    impl std::task::Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("this waker panics");
        }
    }
    let waker = Waker::from(Arc::new(Panics));
    let mut cx = Context::from_waker(&waker);
    let limit = Duration::from_secs(20);
    giong::block_on(async {
        let notify = Arc::new(Notify::new());
        let mut broken = [0, 1].map(|_| Box::pin(notify.notified()));
        for waits in &mut broken {
            assert!(waits.as_mut().poll(&mut cx).is_pending());
        }
        let last = notify.clone();
        let last = giong::spawn(async move { last.notified().await });
        giong::yield_now().await;
        notify.notify_waiters();
        let told = timeout(limit, last).await.expect("nobody woke it");
        told.unwrap();

        let (tx, rx) = giong::sync::mpsc::bounded(1);
        tx.try_send(0).unwrap();
        let mut broken = [0, 1].map(|_| Box::pin(tx.send(1)));
        for waits in &mut broken {
            assert!(waits.as_mut().poll(&mut cx).is_pending());
        }
        let last = tx.clone();
        let last = giong::spawn(async move { last.send(2).await.is_err() });
        giong::yield_now().await;
        drop(rx);
        let closed = timeout(limit, last).await.expect("nobody woke it");
        assert!(closed.unwrap());
    });
}

/// Whoever waits leaves a clone of its waker, and a waker made by hand may
/// panic in that. It was counted among those that wait by then, and nobody else
/// got a place any more. A receive that finds the last value leaves one too, for
/// the next: it lost the value by that, and the sender that had been given the
/// room never heard of it.
#[test]
fn a_waker_that_panics_when_cloned_keeps_nobody_else_waiting() {
    use giong::sync::mpsc;
    use std::cell::Cell;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::task::{RawWaker, RawWakerVTable};
    thread_local! {
        /// How many clones it lets anybody make before it panics.
        static LEFT: Cell<usize> = const { Cell::new(0) };
    }
    fn clone(_: *const ()) -> RawWaker {
        let left = LEFT.get().checked_sub(1);
        LEFT.set(left.expect("this waker panics when it is cloned"));
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, |_| {}, |_| {}, |_| {});
    // SAFETY: the functions use no data.
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.try_send(0).unwrap();
        let send = AssertUnwindSafe(|| pin!(tx.send(1)).poll(&mut cx).is_ready());
        assert!(catch_unwind(send).is_err(), "it was not cloned");

        assert_eq!(rx.try_recv(), Ok(0));
        tx.try_send(2).unwrap();
        let sender = giong::spawn(async move { tx.send(3).await.is_ok() });
        giong::yield_now().await;
        assert_eq!(pin!(rx.recv()).poll(&mut cx), Poll::Ready(Some(2)));
        let next = timeout(HANG, rx.recv()).await;
        assert_eq!(next.expect("nobody woke the sender"), Some(3));
        assert!(sender.await.unwrap());

        // It waits for more than there are: nobody will give any back.
        let permits = Semaphore::new(1);
        let mut acquire = || {
            let poll = || pin!(permits.acquire_many(2)).poll(&mut cx).is_ready();
            catch_unwind(AssertUnwindSafe(poll)).ok()
        };
        assert_eq!(acquire(), None, "it was not cloned");
        assert!(permits.try_acquire().is_ok());
        // One clone is made, and it is the one that is kept: a second, once
        // the semaphore says that somebody waits, could panic too late.
        LEFT.set(1);
        assert_eq!(acquire(), Some(false));
        assert!(permits.try_acquire().is_ok());
    });
}

/// Whoever sends, or drops its end, calls the waker of the other end. What
/// that one panics with was the loss of the caller, and aborted the process
/// when the caller was a task that dropped its end because of a panic.
#[test]
fn a_waker_that_panics_is_no_loss_of_whoever_calls_it() {
    use giong::sync::{mpsc, oneshot};
    struct Panics(AtomicUsize);
    impl std::task::Wake for Panics {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
            panic!("this waker panics");
        }
    }
    /// Drops `end` in a task that panics.
    async fn unwind(end: impl Sized + 'static) {
        let task = giong::spawn(async move {
            let _end = end;
            panic!("on purpose");
        });
        let why = task.await.unwrap_err().try_into_panic().unwrap();
        assert_eq!(why.downcast_ref::<&str>(), Some(&"on purpose"));
    }
    let panics = Arc::new(Panics(AtomicUsize::new(0)));
    let waker = Waker::from(panics.clone());
    let mut cx = Context::from_waker(&waker);
    let mut calls = 0;
    // One call of the waker since the last look.
    let mut called = move || {
        calls += 1;
        assert_eq!(panics.0.load(Ordering::Relaxed), calls);
    };
    giong::block_on(async {
        // A value sent, a sender dropped, a receiver dropped.
        let (tx, mut rx) = oneshot::channel();
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        tx.send(1).unwrap();
        called();
        assert_eq!(rx.await, Ok(1));
        let (tx, mut rx) = oneshot::channel::<()>();
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        unwind(tx).await;
        called();
        assert!(rx.await.is_err());
        let (tx, rx) = oneshot::channel::<()>();
        let mut closed = Box::pin(tx.closed());
        assert!(closed.as_mut().poll(&mut cx).is_pending());
        unwind(rx).await;
        called();
        closed.await;

        let (tx, mut rx) = mpsc::unbounded();
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        tx.send(2).unwrap();
        called();
        assert_eq!(rx.recv().await, Some(2));
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        unwind(tx).await;
        called();
        assert_eq!(rx.recv().await, None);

        let (tx, mut rx) = mpsc::bounded(1);
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        tx.send(3).await.unwrap();
        called();
        assert_eq!(rx.recv().await, Some(3));
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        tx.try_send(4).unwrap();
        called();
        assert_eq!(rx.recv().await, Some(4));
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        unwind(tx).await;
        called();
        assert_eq!(rx.recv().await, None);
    });
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn notify_ping_pong_between_threads_loses_no_wake_up() {
    let ping = Arc::new(Notify::new());
    let pong = Arc::new(Notify::new());
    let (p2, q2) = (ping.clone(), pong.clone());
    let other = std::thread::spawn(move || {
        giong::block_on(async move {
            for _ in 0..2_000 {
                timeout(HANG, p2.notified()).await.unwrap();
                q2.notify_one();
            }
        })
    });
    giong::block_on(async move {
        for _ in 0..2_000 {
            ping.notify_one();
            timeout(HANG, pong.notified()).await.unwrap();
        }
    });
    other.join().unwrap();
}

// -------------------------------------------------------------------- watch

#[test]
fn watch_reports_changes_and_coalesces_them() {
    giong::block_on(async {
        let (tx, mut rx) = watch::channel(0);
        assert_eq!(rx.has_changed(), Ok(false));
        tx.send(1);
        tx.send(2);
        assert_eq!(rx.has_changed(), Ok(true));
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow(), 2);
        let mut next = pin!(rx.changed());
        assert!(poll_once(next.as_mut()).is_pending());
        tx.send_modify(|v| *v += 1);
        assert!(poll_once(next.as_mut()).is_ready());
        assert_eq!(*tx.borrow(), 3);
    });
}

#[test]
fn watch_closes_after_the_last_value_is_seen() {
    giong::block_on(async {
        let (tx, mut rx) = watch::channel("a");
        let tx2 = tx.clone();
        drop(tx);
        tx2.send("b");
        drop(tx2);
        assert_eq!(rx.has_changed(), Ok(true));
        assert!(rx.changed().await.is_ok());
        assert_eq!(*rx.borrow_and_update(), "b");
        assert!(rx.changed().await.is_err());
        assert!(rx.has_changed().is_err());
    });
}

#[test]
fn watch_stores_a_value_sent_with_no_receiver() {
    giong::block_on(async {
        let (tx, rx) = watch::channel(1);
        drop(rx);
        assert_eq!(tx.receiver_count(), 0);
        tx.send(2);
        let rx = tx.subscribe();
        assert_eq!(*rx.borrow(), 2);
        assert_eq!(rx.has_changed(), Ok(false));
    });
}

#[test]
fn send_modify_clones_only_while_a_snapshot_is_held() {
    giong::block_on(async {
        let (tx, rx) = watch::channel(vec![1]);
        let before = Arc::as_ptr(&tx.borrow());
        tx.send_modify(|v| v.push(2));
        // No snapshot was alive: changed in place.
        assert_eq!(Arc::as_ptr(&tx.borrow()), before);
        let snapshot = rx.borrow();
        tx.send_modify(|v| v.push(3));
        assert_eq!(*snapshot, vec![1, 2]);
        assert_eq!(*rx.borrow(), vec![1, 2, 3]);
    });
}

#[test]
fn watch_closed_waits_for_every_receiver() {
    giong::block_on(async {
        let (tx, rx) = watch::channel(());
        let rx2 = rx.clone();
        let mut closed = pin!(tx.closed());
        assert!(poll_once(closed.as_mut()).is_pending());
        drop(rx);
        assert!(poll_once(closed.as_mut()).is_pending());
        drop(rx2);
        timeout(HANG, closed).await.unwrap();
    });
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn watch_from_another_thread_reaches_the_last_value() {
    giong::block_on(async {
        let (tx, mut rx) = watch::channel(0u32);
        let t = std::thread::spawn(move || {
            for i in 1..=10_000 {
                tx.send(i);
            }
        });
        loop {
            match timeout(HANG, rx.changed()).await.unwrap() {
                Ok(()) => {
                    if *rx.borrow() == 10_000 {
                        break;
                    }
                }
                Err(_) => {
                    assert_eq!(*rx.borrow(), 10_000);
                    break;
                }
            }
        }
        t.join().unwrap();
    });
}

// ---------------------------------------------------------------- broadcast

#[test]
fn every_receiver_gets_every_value() {
    giong::block_on(async {
        let (tx, mut a) = broadcast::channel(4);
        let mut b = tx.subscribe();
        for i in 0..3 {
            assert_eq!(tx.send(i).unwrap(), 2);
        }
        for i in 0..3 {
            assert_eq!(a.recv().await, Ok(i));
            assert_eq!(b.recv().await, Ok(i));
        }
        assert_eq!(a.try_recv(), Err(broadcast::TryRecvError::Empty));
        // A late subscriber sees only what comes after.
        let mut c = a.resubscribe();
        tx.send(9).unwrap();
        assert_eq!(c.recv().await, Ok(9));
    });
}

#[test]
fn a_slow_receiver_is_told_how_far_it_lagged() {
    giong::block_on(async {
        let (tx, mut rx) = broadcast::channel(4);
        for i in 0..10 {
            tx.send(i).unwrap();
        }
        assert_eq!(rx.recv().await, Err(broadcast::RecvError::Lagged(6)));
        for i in 6..10 {
            assert_eq!(rx.recv().await, Ok(i));
        }
        assert_eq!(rx.try_recv(), Err(broadcast::TryRecvError::Empty));
    });
}

#[test]
fn broadcast_closes_after_the_values_are_drained() {
    giong::block_on(async {
        let (tx, mut rx) = broadcast::channel(2);
        let tx2 = tx.clone();
        tx.send(1).unwrap();
        drop(tx);
        tx2.send(2).unwrap();
        drop(tx2);
        assert_eq!(rx.recv().await, Ok(1));
        assert_eq!(rx.recv().await, Ok(2));
        assert_eq!(rx.recv().await, Err(broadcast::RecvError::Closed));
        assert_eq!(rx.try_recv(), Err(broadcast::TryRecvError::Closed));
    });
}

#[test]
fn broadcast_send_without_receivers_hands_the_value_back() {
    let (tx, rx) = broadcast::channel(2);
    drop(rx);
    assert_eq!(tx.send(5).unwrap_err().0, 5);
    assert_eq!(tx.receiver_count(), 0);
}

#[test]
fn broadcast_values_are_dropped_once_everyone_has_them() {
    giong::block_on(async {
        let live = Arc::new(AtomicUsize::new(0));
        let (tx, mut a) = broadcast::channel(8);
        let mut b = tx.subscribe();
        let c = tx.subscribe();
        tx.send(Tracked::new(&live)).unwrap();
        tx.send(Tracked::new(&live)).unwrap();
        assert_eq!(live.load(Ordering::SeqCst), 2);
        drop(c); // never received anything: lets go of both
        let x = a.recv().await.unwrap();
        let y = b.recv().await.unwrap(); // the last receiver: no clone
        assert_eq!(live.load(Ordering::SeqCst), 3);
        drop((x, y));
        assert_eq!(live.load(Ordering::SeqCst), 1);
        drop(b); // the second value is still owed to b and a
        assert_eq!(live.load(Ordering::SeqCst), 1);
        drop(a.recv().await.unwrap());
        assert_eq!(live.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn a_cancelled_recv_loses_nothing() {
    giong::block_on(async {
        let (tx, mut rx) = broadcast::channel(2);
        {
            let mut r = pin!(rx.recv());
            assert!(poll_once(r.as_mut()).is_pending());
        }
        tx.send(1).unwrap();
        {
            let mut r = pin!(rx.recv());
            assert!(poll_once(r.as_mut()).is_ready());
        }
        let mut r = Box::pin(rx.recv());
        assert!(poll_once(r.as_mut()).is_pending());
        tx.send(2).unwrap();
        drop(r); // woken, never looked
        assert_eq!(rx.recv().await, Ok(2));
    });
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn broadcast_fans_out_across_workers() {
    const WORKERS: usize = 4;
    const VALUES: u64 = 2_000;
    let (tx, rx) = broadcast::channel::<u64>(64);
    let rx = Arc::new(std::sync::Mutex::new(rx));
    let totals = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ready = Arc::new(std::sync::Barrier::new(WORKERS + 1));
    let (rx2, totals2, ready2) = (rx.clone(), totals.clone(), ready.clone());
    let runtime = std::thread::spawn(move || {
        on_workers(WORKERS, move |_| {
            let mut rx = rx2.lock().unwrap().resubscribe();
            let (totals, ready) = (totals2.clone(), ready2.clone());
            async move {
                ready.wait();
                let (mut sum, mut lagged) = (0u64, 0u64);
                loop {
                    match timeout(HANG, rx.recv()).await.unwrap() {
                        Ok(v) => sum += v,
                        Err(broadcast::RecvError::Lagged(n)) => lagged += n,
                        Err(broadcast::RecvError::Closed) => break,
                    }
                }
                totals.lock().unwrap().push((sum, lagged));
            }
        });
    });
    ready.wait();
    drop(rx);
    for i in 1..=VALUES {
        tx.send(i).unwrap();
        if i % 32 == 0 {
            std::thread::yield_now();
        }
    }
    drop(tx);
    runtime.join().unwrap();
    let totals = totals.lock().unwrap();
    assert_eq!(totals.len(), WORKERS);
    for &(sum, lagged) in totals.iter() {
        // Every value was received or reported lost, never both.
        assert!(sum <= VALUES * (VALUES + 1) / 2);
        if lagged == 0 {
            assert_eq!(sum, VALUES * (VALUES + 1) / 2);
        }
    }
}

// ----------------------------------------------------------------- interval

/// An interval and its first tick, taken within the period: the second one is
/// due a period after it only then. Where the machine stalled in between,
/// another interval is made.
async fn started(period: Duration) -> (Interval, Instant) {
    loop {
        let mut every = interval(period);
        let first = every.tick().await;
        if first.elapsed() < period {
            return (every, first);
        }
    }
}

#[test]
fn interval_ticks_on_its_schedule() {
    giong::block_on(async {
        let period = Duration::from_millis(20);
        let (mut every, first) = started(period).await;
        let second = every.tick().await;
        assert_eq!(second, first + period);
        // On the grid, whatever the load: a tick taken a period or more late
        // skips to the next deadline ahead.
        let third = every.tick().await;
        assert!(third > second);
        assert_eq!((third - second).as_nanos() % period.as_nanos(), 0);
        assert!(Instant::now() >= third);
        assert_eq!(every.period(), period);
    });
}

#[test]
fn interval_skips_missed_ticks_by_default() {
    giong::block_on(async {
        let period = Duration::from_millis(20);
        let (mut every, start) = started(period).await;
        assert_eq!(every.missed_tick_behavior(), MissedTickBehavior::Skip);
        std::thread::sleep(period * 3 + period / 2); // the worker is stalled
        let late = every.tick().await;
        assert_eq!(late, start + period); // the missed tick fires once
        let next = every.tick().await;
        // ... and the next one is back on the grid, ahead of now.
        assert_eq!((next - start).as_nanos() % period.as_nanos(), 0);
        assert!(next >= start + period * 4);
    });
}

#[test]
fn interval_bursts_or_delays_when_asked() {
    giong::block_on(async {
        let period = Duration::from_millis(20);
        let mut burst = interval(period);
        burst.set_missed_tick_behavior(MissedTickBehavior::Burst);
        let start = burst.tick().await;
        std::thread::sleep(period * 3 + period / 2);
        // Every missed deadline comes out (Skip would go from start + period
        // to start + 4 periods).
        for k in 1..=3 {
            assert_eq!(burst.tick().await, start + period * k);
        }

        let mut delay = interval(period);
        delay.set_missed_tick_behavior(MissedTickBehavior::Delay);
        delay.tick().await;
        std::thread::sleep(period * 2);
        let before = Instant::now();
        delay.tick().await;
        let next = delay.tick().await;
        // The schedule moved to when the late tick was taken.
        assert!(next >= before + period);
    });
}

#[test]
fn interval_at_and_reset_move_the_schedule() {
    giong::block_on(async {
        let period = Duration::from_millis(30);
        let start = Instant::now() + Duration::from_millis(10);
        let mut every = interval_at(start, period);
        assert_eq!(every.tick().await, start);
        sleep(Duration::from_millis(15)).await;
        let before = Instant::now();
        every.reset();
        let next = every.tick().await;
        assert!(next >= before + period);
    });
}

#[test]
fn interval_of_a_period_too_long_for_an_instant_ticks_once_and_waits() {
    giong::block_on(async {
        for behavior in [
            MissedTickBehavior::Skip,
            MissedTickBehavior::Burst,
            MissedTickBehavior::Delay,
        ] {
            // The first tick is at once; the next one is past what an
            // `Instant` can hold, and waits as a `sleep` that long does.
            let mut every = interval(Duration::MAX);
            every.set_missed_tick_behavior(behavior);
            every.tick().await;
            let next = timeout(Duration::from_millis(20), every.tick()).await;
            assert!(next.is_err(), "{behavior:?}: ticked again");
            every.reset();
            let next = timeout(Duration::from_millis(20), every.tick()).await;
            assert!(next.is_err(), "{behavior:?}: ticked after reset");
        }
    });
}

#[test]
#[should_panic(expected = "period above zero")]
fn interval_of_zero_panics() {
    let _ = interval(Duration::ZERO);
}

/// Receivers that take a value and wait for the next one while the send is
/// still waking the others are not woken by that send again: with more of
/// them than one batch of wake-ups, it would go on for as long as they keep
/// coming back.
#[test]
fn a_broadcast_send_wakes_each_waiting_receiver_once() {
    type Recv = Pin<Box<dyn Future<Output = ()> + Send>>;
    struct Inline {
        recv: std::sync::Mutex<Option<Recv>>,
        wakes: Arc<AtomicUsize>,
    }
    impl std::task::Wake for Inline {
        // Polls its receiver where it is woken, as one on another thread
        // may at that very moment.
        fn wake(self: Arc<Self>) {
            // Ends the send that would not end.
            assert!(self.wakes.fetch_add(1, Ordering::SeqCst) < 10_000);
            let waker = self.clone().into();
            let mut recv = self.recv.lock().unwrap();
            let done = recv
                .as_mut()
                .is_some_and(|r| r.as_mut().poll(&mut Context::from_waker(&waker)).is_ready());
            if done {
                *recv = None;
            }
        }
    }
    for receivers in [1, 32, 33, 100] {
        let (tx, rx) = broadcast::channel::<u32>(4);
        let got = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));
        for _ in 0..receivers {
            let mut rx = tx.subscribe();
            let got = got.clone();
            let task = Arc::new(Inline {
                recv: std::sync::Mutex::new(Some(Box::pin(async move {
                    while rx.recv().await.is_ok() {
                        got.fetch_add(1, Ordering::SeqCst);
                    }
                }))),
                wakes: wakes.clone(),
            });
            std::task::Wake::wake(task);
        }
        drop(rx);
        for round in 1..=3 {
            tx.send(round).unwrap();
            assert_eq!(
                wakes.load(Ordering::SeqCst),
                receivers * (1 + round as usize)
            );
            assert_eq!(got.load(Ordering::SeqCst), receivers * round as usize);
        }
        drop(tx);
        assert_eq!(wakes.load(Ordering::SeqCst), receivers * 5);
    }
}

/// Whichever end of a `oneshot` leaves last drops the waker that the receiver
/// left there. A panic in its destructor was the loss of whoever sent.
#[test]
fn a_waker_that_panics_when_dropped_is_no_loss_of_who_sends() {
    struct Bomb;
    impl Wake for Bomb {
        fn wake(self: Arc<Self>) {}
    }
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("the destructor of this waker panics");
        }
    }
    giong::block_on(async {
        let (tx, mut rx) = giong::sync::oneshot::channel();
        let waker = Waker::from(Arc::new(Bomb));
        let polled = Pin::new(&mut rx).poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
        // The channel's is the last reference.
        drop(waker);
        drop(rx);
        assert_eq!(tx.send(1), Err(1));
    });
}

// -------------------------------------------- values whose destructor panics

/// Panics when dropped, if told to.
struct Value(bool);

impl Drop for Value {
    fn drop(&mut self) {
        if self.0 && !std::thread::panicking() {
            panic!("the destructor of this value panics");
        }
    }
}

/// The receiver goes with the values nobody took, and a new value replaces
/// the old one. What one of them panics with is the loss of whoever dropped
/// it: the tasks at the other end were not told, and waited for good.
#[test]
fn a_value_that_panics_when_dropped_keeps_nobody_waiting() {
    giong::block_on(async {
        let (tx, rx) = giong::sync::mpsc::bounded(1);
        assert!(tx.try_send(Value(true)).is_ok());
        let waits = giong::spawn(async move { tx.send(Value(false)).await.is_err() });
        giong::yield_now().await;
        let closes = giong::spawn(async move { drop(rx) });
        assert!(closes.await.unwrap_err().is_panic());
        let closed = timeout(HANG, waits).await.expect("nobody told the sender");
        assert!(closed.unwrap());

        let (tx, mut rx) = watch::channel(Value(true));
        let waits = giong::spawn(async move { rx.changed().await.is_ok() });
        giong::yield_now().await;
        let tx = Arc::new(tx);
        let sender = tx.clone();
        let sends = giong::spawn(async move { sender.send(Value(false)) });
        assert!(sends.await.unwrap_err().is_panic());
        let changed = timeout(HANG, waits).await;
        assert!(changed.expect("nobody told the receiver").unwrap());
    });
}
