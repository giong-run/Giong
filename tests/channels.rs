//! `sync::oneshot` and `sync::mpsc::bounded`: on one worker, across workers
//! and from plain threads, including what happens when either end goes away
//! or a waiting send is cancelled.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong::sync::mpsc::TryRecvError as MpscTryRecvError;
use giong::sync::mpsc::{self, TrySendError};
use giong::sync::oneshot::{self, RecvError, TryRecvError};
use giong::time::{sleep, timeout};

/// Counts its live instances, to check that nothing leaks.
#[derive(Debug)]
struct Tracked(Arc<AtomicUsize>);

impl Tracked {
    fn new(live: &Arc<AtomicUsize>) -> Self {
        live.fetch_add(1, Ordering::SeqCst);
        Self(live.clone())
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

// ------------------------------------------------------------------ oneshot

#[test]
fn oneshot_delivers_one_value_on_one_worker() {
    giong::block_on(async {
        let (tx, rx) = oneshot::channel();
        giong::spawn(async move {
            sleep(Duration::from_millis(5)).await;
            tx.send("done").unwrap();
        });
        assert_eq!(rx.await, Ok("done"));
    });
}

#[test]
fn oneshot_delivers_from_another_thread() {
    giong::block_on(async {
        for i in 0..200 {
            let (tx, rx) = oneshot::channel();
            let thread = std::thread::spawn(move || tx.send(i).unwrap());
            assert_eq!(rx.await, Ok(i));
            thread.join().unwrap();
        }
    });
}

#[test]
fn oneshot_reports_a_sender_dropped_without_sending() {
    giong::block_on(async {
        let (tx, rx) = oneshot::channel::<u32>();
        giong::spawn(async move {
            sleep(Duration::from_millis(5)).await;
            drop(tx);
        });
        assert_eq!(rx.await, Err(RecvError));
    });
}

#[test]
fn oneshot_try_recv_sees_empty_value_and_closed() {
    let (tx, mut rx) = oneshot::channel();
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    tx.send(7).unwrap();
    assert_eq!(rx.try_recv(), Ok(7));
    assert_eq!(rx.try_recv(), Err(TryRecvError::Closed));
}

#[test]
fn oneshot_sender_learns_that_nobody_is_listening() {
    giong::block_on(async {
        let (tx, rx) = oneshot::channel::<u32>();
        assert!(!tx.is_closed());
        giong::spawn(async move {
            sleep(Duration::from_millis(5)).await;
            drop(rx);
        });
        timeout(Duration::from_secs(10), tx.closed()).await.unwrap();
        assert!(tx.is_closed());
        assert_eq!(tx.send(1), Err(1));
    });
}

#[test]
fn oneshot_drops_a_value_nobody_received() {
    let live = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = oneshot::channel();
    tx.send(Tracked::new(&live)).unwrap();
    assert_eq!(live.load(Ordering::SeqCst), 1);
    drop(rx);
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[test]
fn oneshot_receive_can_be_cancelled_and_resumed() {
    giong::block_on(async {
        let (tx, mut rx) = oneshot::channel();
        assert!(timeout(Duration::from_millis(5), &mut rx).await.is_err());
        tx.send(3).unwrap();
        assert_eq!(rx.await, Ok(3));
    });
}

/// The two ends of many channels go at once on two threads, one sending
/// and the other dropping its receiver, sometimes after waiting: every value
/// is dropped exactly once (handed back to the sender or dropped with the
/// receiver), and nothing else is left behind.
#[test]
fn oneshot_values_are_dropped_once_when_both_ends_go_at_once() {
    let live = Arc::new(AtomicUsize::new(0));
    let rounds = if cfg!(miri) { 20 } else { 2_000 };
    for i in 0..rounds {
        let (tx, mut rx) = oneshot::channel();
        let value = Tracked::new(&live);
        let sender = std::thread::spawn(move || {
            // Handed back if the receiver is gone, dropped here then.
            let _ = tx.send(value);
        });
        if i % 2 == 0 {
            // Wait first, so that the sender has a waker to wake.
            giong::block_on(async {
                let _ = timeout(Duration::from_micros(1), &mut rx).await;
            });
        }
        drop(rx);
        sender.join().unwrap();
    }
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

/// `Sender::closed` waits on one thread while the receiver is dropped on
/// another.
#[test]
fn oneshot_closed_wakes_across_threads() {
    let rounds = if cfg!(miri) { 5 } else { 500 };
    giong::block_on(async {
        for _ in 0..rounds {
            let (tx, rx) = oneshot::channel::<u32>();
            let thread = std::thread::spawn(move || drop(rx));
            timeout(Duration::from_secs(10), tx.closed()).await.unwrap();
            assert!(tx.is_closed());
            thread.join().unwrap();
        }
    });
}

/// A receiver polled by one task and then awaited by another (a new waker)
/// still gets the value sent from a third thread.
#[test]
fn oneshot_receiver_moved_to_another_task_gets_the_value() {
    giong::block_on(async {
        let (tx, mut rx) = oneshot::channel();
        assert!(timeout(Duration::from_millis(1), &mut rx).await.is_err());
        let task = giong::spawn(rx);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2));
            tx.send(9).unwrap();
        });
        assert_eq!(task.await.unwrap(), Ok(9));
        thread.join().unwrap();
    });
}

// ------------------------------------------------------------------ bounded

#[test]
fn bounded_send_waits_while_the_channel_is_full() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(2);
        tx.send(1).await.unwrap();
        tx.send(2).await.unwrap();
        assert!(matches!(tx.try_send(3), Err(TrySendError::Full(3))));
        assert!(timeout(Duration::from_millis(10), tx.send(3))
            .await
            .is_err());
        assert_eq!(rx.len(), 2);

        assert_eq!(rx.recv().await, Some(1));
        tx.send(3).await.unwrap();
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(rx.recv().await, Some(3));
        assert!(rx.is_empty());
    });
}

#[test]
fn bounded_waiting_senders_get_room_in_arrival_order() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();
        let mut tasks = Vec::new();
        for i in 1..=5 {
            let tx = tx.clone();
            tasks.push(giong::spawn(async move { tx.send(i).await.unwrap() }));
            // Let each one start waiting before the next is spawned.
            giong::yield_now().await;
        }
        drop(tx);
        let mut got = Vec::new();
        while let Some(i) = rx.recv().await {
            got.push(i);
        }
        assert_eq!(got, [0, 1, 2, 3, 4, 5]);
        for task in tasks {
            task.await.unwrap();
        }
    });
}

#[test]
fn bounded_a_new_sender_does_not_jump_the_line() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();
        let waiting = tx.clone();
        let task = giong::spawn(async move { waiting.send(1).await.unwrap() });
        giong::yield_now().await;
        // A slot frees up and is promised to the waiting sender ...
        assert_eq!(rx.try_recv(), Ok(0));
        // ... so a newcomer cannot take it.
        assert!(matches!(tx.try_send(2), Err(TrySendError::Full(2))));
        task.await.unwrap();
        assert_eq!(rx.recv().await, Some(1));
    });
}

#[test]
fn bounded_a_cancelled_send_gives_its_place_to_the_next() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.send(0).await.unwrap();

        // Gives up while still in line.
        assert!(timeout(Duration::from_millis(5), tx.send(99))
            .await
            .is_err());

        // Two more wait; the first is granted a slot but aborted before it
        // can use it, so the slot must go to the second.
        let first = {
            let tx = tx.clone();
            giong::spawn(async move { tx.send(1).await.unwrap() })
        };
        giong::yield_now().await;
        let second = {
            let tx = tx.clone();
            giong::spawn(async move { tx.send(2).await.unwrap() })
        };
        giong::yield_now().await;
        assert_eq!(rx.try_recv(), Ok(0));
        first.abort();
        second.await.unwrap();
        assert_eq!(rx.recv().await, Some(2));
        assert!(first.await.unwrap_err().is_cancelled());
        assert!(rx.is_empty());
    });
}

#[test]
fn bounded_senders_get_their_value_back_when_the_receiver_goes() {
    giong::block_on(async {
        let (tx, rx) = mpsc::bounded(1);
        tx.send(String::from("queued")).await.unwrap();
        let waiting = {
            let tx = tx.clone();
            giong::spawn(async move { tx.send(String::from("waiting")).await })
        };
        giong::yield_now().await;
        drop(rx);
        assert_eq!(waiting.await.unwrap().unwrap_err().0, "waiting");
        assert!(tx.is_closed());
        assert!(matches!(
            tx.try_send(String::new()),
            Err(TrySendError::Closed(_))
        ));
    });
}

#[test]
fn bounded_receiver_drains_then_sees_the_end() {
    let live = Arc::new(AtomicUsize::new(0));
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(4);
        for _ in 0..3 {
            tx.send(Tracked::new(&live)).await.unwrap();
        }
        drop(tx);
        let mut n = 0;
        while let Some(item) = rx.recv().await {
            drop(item);
            n += 1;
        }
        assert_eq!(n, 3);
        // Values left in a dropped channel are dropped too.
        let (tx, rx) = mpsc::bounded(4);
        tx.try_send(Tracked::new(&live)).unwrap();
        drop(rx);
    });
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn bounded_carries_values_between_workers() {
    const WORKERS: usize = 4;
    const PER_WORKER: usize = 2_000;
    let (tx, rx) = mpsc::bounded::<(usize, usize)>(8);
    let rx = Arc::new(Mutex::new(Some(rx)));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    giong::Builder::new()
        .workers(WORKERS)
        .build()
        .unwrap()
        .run(move |worker| {
            let (tx, rx, seen) = (tx.clone(), rx.clone(), seen2.clone());
            async move {
                let producer = giong::spawn(async move {
                    for i in 0..PER_WORKER {
                        tx.send((worker, i)).await.unwrap();
                    }
                });
                if worker == 0 {
                    let mut rx = rx.lock().unwrap().take().unwrap();
                    let mut got = Vec::with_capacity(WORKERS * PER_WORKER);
                    while got.len() < WORKERS * PER_WORKER {
                        got.push(rx.recv().await.unwrap());
                    }
                    *seen.lock().unwrap() = got;
                }
                producer.await.unwrap();
            }
        })
        .unwrap();
    let seen = seen.lock().unwrap();
    // Every value arrived once, and each worker's values in order.
    for worker in 0..WORKERS {
        let mine: Vec<usize> = seen
            .iter()
            .filter(|(w, _)| *w == worker)
            .map(|(_, i)| *i)
            .collect();
        assert_eq!(mine, (0..PER_WORKER).collect::<Vec<_>>());
    }
}

#[test]
fn bounded_works_with_values_that_are_not_send_on_one_worker() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(1);
        let shared = Rc::new(RefCell::new(0));
        let s = shared.clone();
        giong::spawn(async move {
            for _ in 0..10 {
                tx.send(s.clone()).await.unwrap();
            }
        });
        while let Some(rc) = rx.recv().await {
            *rc.borrow_mut() += 1;
        }
        assert_eq!(*shared.borrow(), 10);
    });
}

#[test]
#[should_panic(expected = "capacity of at least 1")]
fn bounded_refuses_a_capacity_of_zero() {
    let _ = mpsc::bounded::<()>(0);
}

#[test]
fn mpsc_try_recv_tells_empty_from_closed() {
    // try_recv returned an Option, which could not tell "nothing yet" from
    // "nothing ever again" without awaiting recv.
    let (tx, mut rx) = mpsc::unbounded();
    assert_eq!(rx.try_recv(), Err(MpscTryRecvError::Empty));
    tx.send(1).unwrap();
    let tx2 = tx.clone();
    drop(tx);
    assert_eq!(rx.try_recv(), Ok(1));
    assert_eq!(rx.try_recv(), Err(MpscTryRecvError::Empty));
    tx2.send(2).unwrap();
    drop(tx2);
    // Values sent before the last sender went are still received.
    assert_eq!(rx.try_recv(), Ok(2));
    assert_eq!(rx.try_recv(), Err(MpscTryRecvError::Closed));

    giong::block_on(async {
        let (tx, mut rx) = mpsc::bounded(2);
        assert_eq!(rx.try_recv(), Err(MpscTryRecvError::Empty));
        tx.send(1).await.unwrap();
        drop(tx);
        assert_eq!(rx.try_recv(), Ok(1));
        assert_eq!(rx.try_recv(), Err(MpscTryRecvError::Closed));
        assert_eq!(rx.recv().await, None);
    });
}

#[test]
fn unbounded_mpsc_closes_when_the_last_sender_goes_and_drops_values_with_the_receiver() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::unbounded::<u32>();
        let senders: Vec<_> = (0..3).map(|_| tx.clone()).collect();
        drop(tx);
        for (i, tx) in senders.iter().enumerate() {
            tx.send(i as u32).unwrap();
        }
        drop(senders);
        for i in 0..3 {
            assert_eq!(rx.recv().await, Some(i));
        }
        assert_eq!(rx.recv().await, None);

        // A receiver waiting in recv is woken when the last sender goes,
        // also from another thread.
        let (tx, mut rx) = mpsc::unbounded::<u32>();
        let dropper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(tx);
        });
        assert!(matches!(
            timeout(Duration::from_secs(5), rx.recv()).await,
            Ok(None)
        ));
        dropper.join().unwrap();

        // Values still queued are dropped with the receiver, and sends fail
        // from then on, handing the value back.
        let alive = Rc::new(());
        let (tx, rx) = mpsc::unbounded::<Rc<()>>();
        tx.send(alive.clone()).unwrap();
        assert_eq!(Rc::strong_count(&alive), 2);
        drop(rx);
        assert_eq!(Rc::strong_count(&alive), 1);
        let back = tx.send(alive.clone()).unwrap_err();
        assert_eq!(Rc::strong_count(&back.0), 2);
    });
}

/// The receiver takes the queue in batches: values from threads outside
/// the runtime and from tasks still arrive whole, each sender's in order,
/// with `try_recv` and `recv` mixed.
#[test]
fn batched_receives_keep_each_senders_order() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::unbounded::<(u32, u32)>();
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    for i in 0..20_000 {
                        tx.send((t, i)).unwrap();
                    }
                })
            })
            .collect();
        let local = tx.clone();
        giong::spawn(async move {
            for i in 0..20_000 {
                local.send((4, i)).unwrap();
                if i % 100 == 0 {
                    giong::yield_now().await;
                }
            }
        });
        drop(tx);
        let mut next = [0u32; 5];
        let mut n = 0;
        loop {
            let item = if n % 3 == 0 {
                match rx.try_recv() {
                    Ok(v) => Some(v),
                    Err(mpsc::TryRecvError::Empty) => rx.recv().await,
                    Err(mpsc::TryRecvError::Closed) => None,
                }
            } else {
                rx.recv().await
            };
            let Some((s, i)) = item else { break };
            assert_eq!(i, next[s as usize], "sender {s} out of order");
            next[s as usize] += 1;
            n += 1;
        }
        assert_eq!(next, [20_000; 5]);
        for t in threads {
            t.join().unwrap();
        }
    });
}

// ------------------------------------------------------------ cooperation

/// Runs `$step` (an expression that awaits and gives `true` while the channel
/// is open) `$n` times, and gives how many steps ran before a task spawned
/// just before the loop got to run: `$n` if it never ran during the loop.
macro_rules! steps_before_a_spawned_task_ran {
    ($n:expr, $step:expr) => {{
        let ran = Rc::new(std::cell::Cell::new(false));
        let flag = ran.clone();
        giong::spawn(async move { flag.set(true) });
        let mut seen = None;
        for i in 0..$n {
            assert!($step, "the channel closed early");
            if seen.is_none() && ran.get() {
                seen = Some(i);
            }
        }
        seen.unwrap_or($n)
    }};
}

#[test]
fn a_channel_that_never_makes_a_task_wait_still_lets_other_tasks_run() {
    const N: usize = 10_000;
    giong::block_on(async {
        // Unbounded: every value is there before the loop, so no receive
        // has to wait, and only the task's budget can make it yield.
        let (tx, mut rx) = mpsc::unbounded();
        for i in 0..N {
            tx.send(i).unwrap();
        }
        let took = steps_before_a_spawned_task_ran!(N, rx.recv().await.is_some());
        assert!(took < N / 10, "the other task waited for {took} receives");

        // Bounded, the same.
        let (tx, mut rx) = mpsc::bounded(N);
        for i in 0..N {
            tx.try_send(i).unwrap();
        }
        let took = steps_before_a_spawned_task_ran!(N, rx.recv().await.is_some());
        assert!(took < N / 10, "the other task waited for {took} receives");
        drop(tx);

        // A bounded sender with room to spare does not wait either.
        let (tx, rx) = mpsc::bounded(N);
        let took = steps_before_a_spawned_task_ran!(N, tx.send(0).await.is_ok());
        assert!(took < N / 10, "the other task waited for {took} sends");
        assert_eq!(rx.len(), N);
    });
}

#[test]
fn receives_off_a_worker_never_run_out_of_budget() {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    // A waker that does nothing, for polling by hand as another executor
    // would. (`Waker::noop` needs a newer Rust than giong's minimum.)
    const VTABLE: RawWakerVTable = RawWakerVTable::new(
        |_| RawWaker::new(std::ptr::null(), &VTABLE),
        |_| {},
        |_| {},
        |_| {},
    );
    // SAFETY: the vtable's functions ignore the data pointer.
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);

    // Also after a runtime ran on this thread and ended.
    giong::block_on(async {});
    const N: usize = 1_000;
    let (tx, mut rx) = mpsc::unbounded();
    let (btx, mut brx) = mpsc::bounded(N);
    for i in 0..N {
        tx.send(i).unwrap();
        btx.try_send(i).unwrap();
    }
    for i in 0..N {
        assert_eq!(pin!(rx.recv()).poll(&mut cx), Poll::Ready(Some(i)));
        assert_eq!(pin!(brx.recv()).poll(&mut cx), Poll::Ready(Some(i)));
    }
    for i in 0..N {
        assert!(matches!(
            pin!(btx.send(i)).poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
    }
}

/// Counts the wake-ups it gets.
struct CountWake(AtomicUsize);

impl std::task::Wake for CountWake {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn counting_waker() -> (Arc<CountWake>, std::task::Waker) {
    let count = Arc::new(CountWake(AtomicUsize::new(0)));
    (count.clone(), std::task::Waker::from(count))
}

/// A receive that took the last queued value leaves its waker in the
/// channel and waits for the next one without the lock; polled again from
/// another task (another waker), it must store that waker instead, and the
/// next value must wake the task that waits now.
#[test]
fn mpsc_receivers_moved_to_another_waker_are_woken() {
    use std::future::Future;
    use std::task::{Context, Poll};

    // Unbounded.
    let (tx, mut rx) = mpsc::unbounded::<u32>();
    let (a, wa) = counting_waker();
    let (b, wb) = counting_waker();
    tx.send(1).unwrap();
    {
        let mut recv = std::pin::pin!(rx.recv());
        assert_eq!(
            recv.as_mut().poll(&mut Context::from_waker(&wa)),
            Poll::Ready(Some(1))
        );
    }
    {
        let mut recv = std::pin::pin!(rx.recv());
        assert!(recv
            .as_mut()
            .poll(&mut Context::from_waker(&wa))
            .is_pending());
        assert!(recv
            .as_mut()
            .poll(&mut Context::from_waker(&wb))
            .is_pending());
        tx.send(2).unwrap();
        assert_eq!(a.0.load(Ordering::SeqCst), 0);
        assert_eq!(b.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            recv.as_mut().poll(&mut Context::from_waker(&wb)),
            Poll::Ready(Some(2))
        );
    }
    drop(tx);
    let mut recv = std::pin::pin!(rx.recv());
    assert_eq!(
        recv.as_mut().poll(&mut Context::from_waker(&wb)),
        Poll::Ready(None)
    );

    // Bounded.
    let (tx, mut rx) = mpsc::bounded::<u32>(4);
    let (a, wa) = counting_waker();
    let (b, wb) = counting_waker();
    tx.try_send(1).unwrap();
    {
        let mut recv = std::pin::pin!(rx.recv());
        assert_eq!(
            recv.as_mut().poll(&mut Context::from_waker(&wa)),
            Poll::Ready(Some(1))
        );
    }
    {
        let mut recv = std::pin::pin!(rx.recv());
        assert!(recv
            .as_mut()
            .poll(&mut Context::from_waker(&wa))
            .is_pending());
        assert!(recv
            .as_mut()
            .poll(&mut Context::from_waker(&wb))
            .is_pending());
        tx.try_send(2).unwrap();
        assert_eq!(a.0.load(Ordering::SeqCst), 0);
        assert_eq!(b.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            recv.as_mut().poll(&mut Context::from_waker(&wb)),
            Poll::Ready(Some(2))
        );
    }
    drop(tx);
    let mut recv = std::pin::pin!(rx.recv());
    assert_eq!(
        recv.as_mut().poll(&mut Context::from_waker(&wb)),
        Poll::Ready(None)
    );
}

/// A receiver waiting without the lock still hears that every sender is
/// gone.
#[test]
fn mpsc_armed_receivers_see_the_last_sender_go() {
    giong::block_on(async {
        let (tx, mut rx) = mpsc::unbounded::<u32>();
        let (btx, mut brx) = mpsc::bounded::<u32>(2);
        tx.send(1).unwrap();
        btx.send(1).await.unwrap();
        let senders = giong::spawn(async move {
            giong::yield_now().await;
            drop(tx);
            drop(btx);
        });
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, None);
        assert_eq!(brx.recv().await, Some(1));
        assert_eq!(brx.recv().await, None);
        senders.await.unwrap();
    });
}

/// `Sender::closed` takes `&self`: several tasks may wait in it at once, and
/// each one hears of the receiver's end. One that gives up leaves the rest
/// waiting.
#[test]
fn oneshot_closed_wakes_every_task_that_waits() {
    giong::block_on(async {
        let (tx, rx) = oneshot::channel::<u32>();
        let tx = std::rc::Rc::new(tx);
        let waiting: Vec<_> = (0..40)
            .map(|i| {
                let tx = tx.clone();
                giong::spawn(async move {
                    if i % 4 == 0 {
                        let gave_up = timeout(Duration::from_millis(1), tx.closed()).await;
                        return gave_up.is_err();
                    }
                    tx.closed().await;
                    true
                })
            })
            .collect();
        for (i, task) in waiting.iter().enumerate() {
            while i % 4 == 0 && !task.is_finished() {
                sleep(Duration::from_millis(1)).await;
            }
        }
        drop(rx);
        for task in waiting {
            let out = timeout(Duration::from_secs(20), task).await;
            assert!(out.expect("a waiting task was never woken").unwrap());
        }
    });
}
