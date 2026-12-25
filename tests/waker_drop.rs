//! Dropping a waker may run code of its owner: the waker of a small
//! executor (a future in an `Arc`, woken by putting the `Arc` in a queue)
//! owns the task, so the last waker let go of drops the task's future, and
//! with it that future's end of the very channel or lock that held the
//! waker. giong lets go of wakers with none of its own locks held.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use giong::sync::{broadcast, mpsc, oneshot, Notify, Semaphore};

type Then = Box<dyn FnOnce() + Send>;

/// Runs its closure when the last waker made from it goes.
struct OnDrop(Mutex<Option<Then>>);

impl Wake for OnDrop {
    fn wake(self: Arc<Self>) {}
}

impl Drop for OnDrop {
    fn drop(&mut self) {
        if let Some(then) = self.0.get_mut().unwrap().take() {
            then();
        }
    }
}

/// A waker that runs `then` when its last clone is dropped, and counts it.
fn waker(ran: &Arc<AtomicUsize>, then: impl FnOnce() + Send + 'static) -> Waker {
    let ran = ran.clone();
    Waker::from(Arc::new(OnDrop(Mutex::new(Some(Box::new(move || {
        then();
        ran.fetch_add(1, Ordering::SeqCst);
    }))))))
}

/// Polls `fut` once with a waker that is left to whoever `fut` gave it to.
fn poll_with<F: Future + ?Sized>(fut: Pin<&mut F>, waker: Waker) {
    assert!(fut.poll(&mut Context::from_waker(&waker)).is_pending());
}

/// Runs `f` on a thread of its own: a lock taken twice hangs it (which only
/// the limit shows), or panics.
fn on_a_thread(f: impl FnOnce(&Arc<AtomicUsize>) + Send + 'static) {
    let (done, wait) = std_mpsc::channel();
    let thread = std::thread::spawn(move || {
        let ran = Arc::new(AtomicUsize::new(0));
        f(&ran);
        done.send(ran.load(Ordering::SeqCst)).unwrap();
    });
    match wait.recv_timeout(Duration::from_secs(60)) {
        Ok(ran) => assert_ne!(ran, 0, "no waker was dropped"),
        Err(std_mpsc::RecvTimeoutError::Timeout) => panic!("a waker was dropped under a lock"),
        Err(std_mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().unwrap_err())
        }
    }
}

#[test]
fn an_unbounded_channel_lets_go_of_wakers_unlocked() {
    on_a_thread(|ran| {
        let (tx, mut rx) = mpsc::unbounded::<u32>();
        {
            let mut recv = std::pin::pin!(rx.recv());
            // Replaced by the next task's waker.
            let other = tx.clone();
            poll_with(recv.as_mut(), waker(ran, move || drop(other)));
            let other = tx.clone();
            poll_with(recv.as_mut(), waker(ran, move || drop(other)));
        }
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        // Gone with the receiver.
        drop(rx);
        assert_eq!(ran.load(Ordering::SeqCst), 2);
        assert!(tx.send(1).is_err());
    });
}

#[test]
fn a_bounded_channel_lets_go_of_wakers_unlocked() {
    on_a_thread(|ran| {
        let (tx, mut rx) = mpsc::bounded::<u32>(1);
        {
            let mut recv = std::pin::pin!(rx.recv());
            let other = tx.clone();
            poll_with(recv.as_mut(), waker(ran, move || drop(other)));
            let other = tx.clone();
            poll_with(recv.as_mut(), waker(ran, move || drop(other)));
        }
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        tx.try_send(0).unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), 2);
        // A sender in line.
        let sender = tx.clone();
        let mut send = std::pin::pin!(sender.send(1));
        let other = tx.clone();
        poll_with(send.as_mut(), waker(ran, move || drop(other)));
        let other = tx.clone();
        poll_with(send.as_mut(), waker(ran, move || drop(other)));
        assert_eq!(ran.load(Ordering::SeqCst), 3);
        // A receiver that goes while it waits.
        rx.try_recv().unwrap();
        let (tx, mut rx) = mpsc::bounded::<u32>(1);
        let other = tx.clone();
        poll_with(
            std::pin::pin!(rx.recv()).as_mut(),
            waker(ran, move || drop(other)),
        );
        let before = ran.load(Ordering::SeqCst);
        drop(rx);
        assert_eq!(ran.load(Ordering::SeqCst), before + 1);
        assert!(tx.is_closed());
    });
}

#[cfg(feature = "unstable-local-sync")]
#[test]
fn a_local_channel_lets_go_of_wakers_unborrowed() {
    use giong::sync::local;
    use std::cell::RefCell;

    thread_local! {
        static UNBOUNDED: RefCell<Vec<local::UnboundedSender<u32>>> =
            const { RefCell::new(Vec::new()) };
        static BOUNDED: RefCell<Vec<local::Sender<u32>>> = const { RefCell::new(Vec::new()) };
    }
    // The wakers are `Send`, the halves are not: the closures find them in
    // this thread's lists.
    let unbounded = || {
        let tx = UNBOUNDED.with(|l| l.borrow_mut().pop());
        let _ = tx.expect("a sender").is_closed();
    };
    let bounded = || {
        let tx = BOUNDED.with(|l| l.borrow_mut().pop());
        let _ = tx.expect("a sender").is_closed();
    };
    on_a_thread(move |ran| {
        let (tx, mut rx) = local::unbounded::<u32>();
        UNBOUNDED.with(|l| l.borrow_mut().extend([tx.clone(), tx.clone()]));
        {
            let mut recv = std::pin::pin!(rx.recv());
            poll_with(recv.as_mut(), waker(ran, unbounded));
            poll_with(recv.as_mut(), waker(ran, unbounded));
        }
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        drop(rx);
        assert_eq!(ran.load(Ordering::SeqCst), 2);

        let (tx, mut rx) = local::bounded::<u32>(1);
        BOUNDED.with(|l| {
            l.borrow_mut()
                .extend([tx.clone(), tx.clone(), tx.clone(), tx.clone()])
        });
        tx.try_send(0).unwrap();
        {
            let mut send = std::pin::pin!(tx.send(1));
            poll_with(send.as_mut(), waker(ran, bounded));
            poll_with(send.as_mut(), waker(ran, bounded));
        }
        assert_eq!(ran.load(Ordering::SeqCst), 4);
        rx.try_recv().unwrap();
        {
            let mut recv = std::pin::pin!(rx.recv());
            poll_with(recv.as_mut(), waker(ran, bounded));
            poll_with(recv.as_mut(), waker(ran, bounded));
        }
        assert_eq!(ran.load(Ordering::SeqCst), 5);
        drop(rx);
        assert_eq!(ran.load(Ordering::SeqCst), 6);
    });
}

#[test]
fn the_waiting_primitives_let_go_of_wakers_unlocked() {
    on_a_thread(|ran| {
        // Each closure needs the lock of the list its waker was in.
        let sem = Arc::new(Semaphore::new(0));
        let mut acquire = Box::pin(sem.acquire());
        for _ in 0..2 {
            let other = sem.clone();
            poll_with(
                acquire.as_mut(),
                waker(ran, move || {
                    // Joins the line, and leaves it.
                    poll_with(
                        std::pin::pin!(other.acquire()).as_mut(),
                        Waker::noop().clone(),
                    );
                }),
            );
        }
        drop(acquire);
        assert_eq!(ran.load(Ordering::SeqCst), 2);

        let notify = Arc::new(Notify::new());
        let mut notified = Box::pin(notify.notified());
        for _ in 0..2 {
            let other = notify.clone();
            poll_with(
                notified.as_mut(),
                waker(ran, move || {
                    poll_with(
                        std::pin::pin!(other.notified()).as_mut(),
                        Waker::noop().clone(),
                    );
                }),
            );
        }
        drop(notified);
        assert_eq!(ran.load(Ordering::SeqCst), 4);

        let (tx, mut rx) = broadcast::channel::<u32>(1);
        let mut recv = Box::pin(rx.recv());
        for _ in 0..2 {
            let other = tx.clone();
            poll_with(
                recv.as_mut(),
                waker(ran, move || {
                    other.receiver_count();
                }),
            );
        }
        drop(recv);
        assert_eq!(ran.load(Ordering::SeqCst), 6);
    });
}

#[test]
fn a_oneshot_sender_lets_go_of_wakers_unlocked() {
    on_a_thread(|ran| {
        let (tx, rx) = oneshot::channel::<u32>();
        let tx = Arc::new(tx);
        {
            let mut closed = Box::pin(tx.closed());
            for _ in 0..2 {
                let other = tx.clone();
                poll_with(
                    closed.as_mut(),
                    waker(ran, move || {
                        poll_with(
                            std::pin::pin!(other.closed()).as_mut(),
                            Waker::noop().clone(),
                        );
                    }),
                );
            }
        }
        assert_ne!(ran.load(Ordering::SeqCst), 0);
        drop(rx);
        assert!(tx.is_closed());
    });
}

/// Dropping a task often wakes others: here a child of the very scope whose
/// run moves to another task.
#[test]
fn a_scope_lets_go_of_wakers_unlocked() {
    use giong::task::{Scope, TaskGroup};

    on_a_thread(|ran| {
        let ran = ran.clone();
        giong::block_on(async move {
            let child: Arc<Mutex<Option<Waker>>> = Arc::default();
            let scope = Scope::new();
            let keep = child.clone();
            drop(scope.spawn(std::future::poll_fn(move |cx| {
                *keep.lock().unwrap() = Some(cx.waker().clone());
                std::task::Poll::<std::io::Result<()>>::Pending
            })));
            let mut run = Box::pin(scope.run(std::future::pending::<std::io::Result<()>>()));
            for _ in 0..3 {
                let of = child.clone();
                poll_with(
                    run.as_mut(),
                    waker(&ran, move || {
                        if let Some(waker) = of.lock().unwrap().take() {
                            waker.wake();
                        }
                    }),
                );
                assert!(child.lock().unwrap().is_some(), "the child is polled");
            }
            assert_eq!(ran.load(Ordering::SeqCst), 2);
            drop(run);
            // The last waker holds the child's, and that one the scope.
            drop(child.lock().unwrap().take());

            let mut group = TaskGroup::new();
            group.spawn(std::future::pending::<()>());
            let before = ran.load(Ordering::SeqCst);
            for _ in 0..3 {
                let waker = waker(&ran, || ());
                let mut cx = Context::from_waker(&waker);
                assert!(group.poll_join_next(&mut cx).is_pending());
            }
            assert_eq!(ran.load(Ordering::SeqCst), before + 2);
        });
    });
}

/// A sleep (or a wait for the shutdown) that a waker took with it is off the
/// worker's books, wherever the waker was let go of.
#[test]
fn timers_let_go_of_wakers_unborrowed() {
    use giong::time::{sleep, Alarm, Sleep};

    thread_local! {
        static OWNED: std::cell::RefCell<Vec<Pin<Box<Sleep>>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    on_a_thread(|ran| {
        let ran = ran.clone();
        giong::block_on(async move {
            let long = Duration::from_secs(3600);
            let before = giong::observe::worker_stats().timers;
            let mut waiting = Box::pin(sleep(long));
            for _ in 0..3 {
                // The task of this waker sleeps too.
                let mut own = Box::pin(sleep(long));
                poll_with(own.as_mut(), Waker::noop().clone());
                OWNED.with(|o| o.borrow_mut().push(own));
                poll_with(
                    waiting.as_mut(),
                    waker(&ran, || {
                        let own = OWNED.with(|o| o.borrow_mut().remove(0));
                        drop(own);
                    }),
                );
            }
            assert_eq!(ran.load(Ordering::SeqCst), 2);
            drop(waiting);
            assert_eq!(ran.load(Ordering::SeqCst), 3);
            assert_eq!(giong::observe::worker_stats().timers, before);

            // An alarm drops the last waker as its time comes.
            let mut alarm = Alarm::new();
            let now = std::time::Instant::now();
            for _ in 0..3 {
                let mut own = Box::pin(sleep(long));
                poll_with(own.as_mut(), Waker::noop().clone());
                OWNED.with(|o| o.borrow_mut().push(own));
                let waker = waker(&ran, || {
                    let own = OWNED.with(|o| o.borrow_mut().remove(0));
                    drop(own);
                });
                let mut cx = Context::from_waker(&waker);
                assert!(alarm.poll_until(now + long, &mut cx).is_pending());
            }
            assert_eq!(ran.load(Ordering::SeqCst), 5);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(alarm.poll_until(now, &mut cx).is_ready());
            assert_eq!(ran.load(Ordering::SeqCst), 6);
            assert_eq!(giong::observe::worker_stats().timers, before);
        });
    });
}
