//! Dropping a waker may run code of its owner: the waker of a small
//! executor (a future in an `Arc`, woken by putting the `Arc` in a queue)
//! owns the task, so the last waker let go of drops the task's future, and
//! with it that future's end of the very channel or lock that held the
//! waker. giong lets go of wakers with none of its own locks held, and calls
//! them so too.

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

#[test]
fn a_reservation_and_a_shutdown_signal_let_go_of_wakers_unlocked() {
    use giong::budget::{Budget, Limits};

    on_a_thread(|ran| {
        let ran = ran.clone();
        giong::block_on(async move {
            // The task of the waker holds what the reservation waits for.
            let budget = Budget::new("full", Limits::new().memory(10));
            let held = budget.try_reserve(10).unwrap();
            let mut waits = Box::pin(budget.reserve(10));
            poll_with(waits.as_mut(), waker(&ran, move || drop(held)));
            let mut cx = Context::from_waker(Waker::noop());
            let _ = waits.as_mut().poll(&mut cx);
            assert_eq!(ran.load(Ordering::SeqCst), 1);
            assert!(waits.as_mut().poll(&mut cx).is_ready());

            let mut waits = Box::pin(giong::shutdown_signal());
            for _ in 0..2 {
                let then = || {
                    poll_with(
                        std::pin::pin!(giong::shutdown_signal()).as_mut(),
                        Waker::noop().clone(),
                    );
                };
                poll_with(waits.as_mut(), waker(&ran, then));
            }
            assert_eq!(ran.load(Ordering::SeqCst), 2);
        });
    });
}

/// The task of the waker polls the run in which the child returns: that puts
/// the value into the very handle that lets go of the waker.
#[test]
fn the_handle_of_a_scopes_child_lets_go_of_wakers_unborrowed() {
    use giong::task::{Scope, ScopeHandle};
    use std::cell::RefCell;

    thread_local! {
        static HANDLE: RefCell<Option<ScopeHandle<u32>>> = const { RefCell::new(None) };
        static RUN: RefCell<Option<Pin<Box<dyn Future<Output = ()>>>>> =
            const { RefCell::new(None) };
    }
    on_a_thread(|ran| {
        let ran = ran.clone();
        giong::block_on(async move {
            let mut run = Box::pin(async {
                let scope = Scope::new();
                let child = scope.spawn(async { Ok::<_, std::io::Error>(7) });
                HANDLE.set(Some(child));
                giong::yield_now().await;
                scope.run(async { Ok(()) }).await.unwrap();
            });
            poll_with(run.as_mut(), Waker::noop().clone());
            RUN.set(Some(run));
            let mut handle = Box::pin(HANDLE.take().unwrap());
            let finish = || {
                let mut run = RUN.take().unwrap();
                let mut cx = Context::from_waker(Waker::noop());
                assert!(run.as_mut().poll(&mut cx).is_ready());
            };
            poll_with(handle.as_mut(), waker(&ran, finish));
            let _ = handle
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            assert_eq!(handle.await, 7);
        });
    });
}

/// On Windows the second socket on an address has a thread take what comes in
/// for both, and wakes the task that waits on the first, whose waker may own
/// that socket. (Elsewhere the kernel shares the address, and wakes nobody.)
#[test]
#[cfg_attr(miri, ignore = "Miri does not share an address")]
fn a_second_socket_on_an_address_wakes_the_task_of_the_first_unlocked() {
    use giong::net::{TcpListener, UdpSocket};
    use std::cell::RefCell;

    type Waits = Pin<Box<dyn Future<Output = ()>>>;
    // Outside the waker, which has to be `Send`.
    thread_local!(static FIRST: RefCell<Option<Waits>> = const { RefCell::new(None) });
    struct OwnsFirst(Arc<AtomicUsize>);
    impl Wake for OwnsFirst {
        fn wake(self: Arc<Self>) {
            drop(FIRST.take());
        }
    }
    impl Drop for OwnsFirst {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    /// Has `first` wait, calls `second`, and says whether that woke it.
    fn woken(ran: &Arc<AtomicUsize>, mut first: Waits, second: impl FnOnce()) -> bool {
        let waker = Waker::from(Arc::new(OwnsFirst(ran.clone())));
        poll_with(first.as_mut(), waker);
        FIRST.set(Some(first));
        second();
        FIRST.take().is_none()
    }

    on_a_thread(|ran| {
        let ran = ran.clone();
        giong::block_on(async move {
            let first = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = first.local_addr().unwrap();
            let accept = Box::pin(async move { drop(first.accept().await) });
            let second = || drop(TcpListener::bind(addr).unwrap());
            assert_eq!(woken(&ran, accept, second), cfg!(windows));

            // One bound to port 0 shares it with nobody.
            let first = loop {
                let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = free.local_addr().unwrap();
                drop(free);
                if let Ok(first) = UdpSocket::bind(addr) {
                    break first;
                }
            };
            let addr = first.local_addr().unwrap();
            let recv = Box::pin(async move { drop(first.recv_from().await) });
            let second = || drop(UdpSocket::bind(addr).unwrap());
            assert_eq!(woken(&ran, recv, second), cfg!(windows));
        });
    });
}

/// The task of the waker owns a runtime, which takes the work it was sent
/// with it: that cancels the very handles that let go of the waker.
#[test]
fn the_handles_of_work_elsewhere_let_go_of_wakers_unlocked() {
    /// A runtime on a thread of its own, which goes with this.
    struct Elsewhere(giong::Handle, Option<std::thread::JoinHandle<()>>);
    impl Drop for Elsewhere {
        fn drop(&mut self) {
            self.0.shutdown();
            self.1.take().unwrap().join().unwrap();
        }
    }
    let elsewhere = || {
        let (tell, told) = std_mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = giong::Builder::new().max_blocking_threads(1);
            let ends = async move {
                tell.send(giong::handle()).unwrap();
                giong::shutdown_signal().await;
            };
            runtime.block_on(ends).unwrap();
        });
        Elsewhere(told.recv().unwrap(), Some(thread))
    };
    fn cancelled<H>(ran: &Arc<AtomicUsize>, owner: Elsewhere, handle: H)
    where
        H: Future<Output = Result<(), giong::JoinError>>,
    {
        let before = ran.load(Ordering::SeqCst);
        let mut handle = Box::pin(handle);
        poll_with(handle.as_mut(), waker(ran, move || drop(owner)));
        let mut cx = Context::from_waker(Waker::noop());
        let _ = handle.as_mut().poll(&mut cx);
        assert_eq!(ran.load(Ordering::SeqCst), before + 1);
        match handle.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(Err(e)) => assert!(e.is_cancelled()),
            other => panic!("{other:?}"),
        }
    }
    on_a_thread(move |ran| {
        let owner = elsewhere();
        let handle = owner.0.spawn_on(0, std::future::pending::<()>);
        cancelled(ran, owner, handle);

        let owner = elsewhere();
        // The one blocking thread is held until the second job is gone.
        let (release, held) = std_mpsc::channel::<()>();
        drop(owner.0.spawn_blocking(move || held.recv().is_ok()));
        let handle = owner.0.spawn_blocking(move || drop(release));
        cancelled(ran, owner, handle);
    });
}

/// A task that has used up its share of the turn is woken by the channel it
/// is about to use, and that waker may look at the channel.
#[test]
fn a_channel_that_yields_wakes_the_task_unlocked() {
    use std::cell::RefCell;

    thread_local! {
        /// What the waker does: here, since a waker has to be `Send`.
        static LOOK: RefCell<Box<dyn Fn()>> = RefCell::new(Box::new(|| ()));
    }
    struct Looks(Arc<AtomicUsize>);
    impl Wake for Looks {
        fn wake(self: Arc<Self>) {
            LOOK.with_borrow(|look| look());
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    /// Polls until the task is told to yield. A channel that is read has
    /// more in it than a task may take in one turn.
    fn until_told(
        ran: &Arc<AtomicUsize>,
        look: impl Fn() + 'static,
        mut poll: impl FnMut(&mut Context<'_>) -> bool,
    ) {
        let before = ran.load(Ordering::SeqCst);
        LOOK.set(Box::new(look));
        let waker = Waker::from(Arc::new(Looks(ran.clone())));
        while poll(&mut Context::from_waker(&waker)) {}
        assert_eq!(ran.load(Ordering::SeqCst), before + 1, "not told");
    }

    on_a_thread(|ran| {
        let ran = ran.clone();
        giong::block_on(async move {
            let (tx, mut rx) = mpsc::bounded(1_000);
            let same = tx.clone();
            let look = move || assert!(!same.is_closed());
            until_told(&ran, look.clone(), |cx| {
                std::pin::pin!(tx.send(1)).poll(cx).is_ready()
            });
            while tx.try_send(1).is_ok() {}
            until_told(&ran, look, |cx| {
                std::pin::pin!(rx.recv()).poll(cx).is_ready()
            });
            #[cfg(feature = "unstable-local-sync")]
            {
                use giong::sync::local;

                let (tx, mut rx) = local::bounded(1_000);
                let same = tx.clone();
                let look = move || assert!(!same.is_closed());
                until_told(&ran, look.clone(), |cx| {
                    std::pin::pin!(tx.send(1)).poll(cx).is_ready()
                });
                while tx.try_send(1).is_ok() {}
                until_told(&ran, look, |cx| {
                    std::pin::pin!(rx.recv()).poll(cx).is_ready()
                });
                let (tx, mut rx) = local::unbounded();
                (0..1_000).for_each(|n| tx.send(n).unwrap());
                let look = move || assert!(!tx.is_closed());
                until_told(&ran, look, |cx| {
                    std::pin::pin!(rx.recv()).poll(cx).is_ready()
                });
            }
        });
    });
}
