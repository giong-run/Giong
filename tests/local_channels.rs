//! `sync::local`: the channels between tasks of one thread, unbounded and
//! bounded, including what happens when either end goes away or a waiting
//! send is cancelled.
#![cfg(feature = "unstable-local-sync")]

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use giong::sync::local::{self, TryRecvError, TrySendError};
use giong::time::timeout;

/// Counts its live instances, to check that nothing leaks.
struct Tracked(Rc<Cell<usize>>);

impl Tracked {
    fn new(live: &Rc<Cell<usize>>) -> Self {
        live.set(live.get() + 1);
        Self(live.clone())
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

// ---------------------------------------------------------------- unbounded

#[test]
fn unbounded_delivers_in_order_and_closes_when_the_last_sender_goes() {
    giong::block_on(async {
        let (tx, mut rx) = local::unbounded::<u32>();
        let senders: Vec<_> = (0..3).map(|_| tx.clone()).collect();
        drop(tx);
        for (i, tx) in senders.iter().enumerate() {
            tx.send(i as u32).unwrap();
        }
        assert_eq!(rx.len(), 3);
        drop(senders);
        for i in 0..3 {
            assert_eq!(rx.recv().await, Some(i));
        }
        assert_eq!(rx.recv().await, None);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Closed));
    });
}

#[test]
fn unbounded_wakes_a_waiting_receiver() {
    giong::block_on(async {
        let (tx, mut rx) = local::unbounded();
        let task = giong::spawn(async move {
            let mut got = Vec::new();
            while let Some(i) = rx.recv().await {
                got.push(i);
            }
            got
        });
        for i in 0..100 {
            tx.send(i).unwrap();
            if i % 7 == 0 {
                giong::yield_now().await;
            }
        }
        // The receiver waits in recv; dropping the last sender wakes it.
        giong::yield_now().await;
        drop(tx);
        assert_eq!(task.await.unwrap(), (0..100).collect::<Vec<_>>());
    });
}

#[test]
fn unbounded_try_recv_tells_empty_from_closed() {
    let (tx, mut rx) = local::unbounded();
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    tx.send(1).unwrap();
    let tx2 = tx.clone();
    drop(tx);
    assert_eq!(rx.try_recv(), Ok(1));
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    tx2.send(2).unwrap();
    drop(tx2);
    assert_eq!(rx.try_recv(), Ok(2));
    assert_eq!(rx.try_recv(), Err(TryRecvError::Closed));
}

#[test]
fn unbounded_drops_queued_values_with_the_receiver_and_hands_sends_back() {
    let live = Rc::new(Cell::new(0));
    let (tx, rx) = local::unbounded();
    tx.send(Tracked::new(&live)).unwrap();
    tx.send(Tracked::new(&live)).unwrap();
    assert_eq!(live.get(), 2);
    assert!(!tx.is_closed());
    drop(rx);
    assert_eq!(live.get(), 0);
    assert!(tx.is_closed());
    let back = tx.send(Tracked::new(&live)).unwrap_err();
    assert_eq!(live.get(), 1);
    drop(back);
    assert_eq!(live.get(), 0);
}

#[test]
fn a_value_dropped_with_the_receiver_may_send_on_the_channel() {
    // A queued value whose destructor sends on the same channel: the
    // receiver drops what is left only after it lets go of the channel.
    struct SendsOnDrop(Option<local::UnboundedSender<SendsOnDrop>>);
    impl Drop for SendsOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                assert!(tx.send(SendsOnDrop(None)).is_err());
            }
        }
    }
    let (tx, rx) = local::unbounded();
    tx.send(SendsOnDrop(Some(tx.clone()))).unwrap();
    drop(rx);
}

// ------------------------------------------------------------------ bounded

#[test]
fn bounded_send_waits_while_the_channel_is_full() {
    giong::block_on(async {
        let (tx, mut rx) = local::bounded(2);
        assert_eq!(tx.capacity(), 2);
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
        let (tx, mut rx) = local::bounded(1);
        tx.send(0).await.unwrap();
        let mut tasks = Vec::new();
        for i in 1..=5 {
            let tx = tx.clone();
            tasks.push(giong::spawn(async move { tx.send(i).await.unwrap() }));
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
        let (tx, mut rx) = local::bounded(1);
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
        let (tx, mut rx) = local::bounded(1);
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
        // The line is empty again: a send goes straight through.
        assert!(tx.try_send(3).is_ok());
    });
}

#[test]
fn bounded_senders_get_their_value_back_when_the_receiver_goes() {
    giong::block_on(async {
        let (tx, rx) = local::bounded(1);
        tx.send(String::from("queued")).await.unwrap();
        let waiting = {
            let tx = tx.clone();
            giong::spawn(async move { tx.send(String::from("waiting")).await })
        };
        // A second waiting send that is cancelled after the receiver goes.
        let cancelled = {
            let tx = tx.clone();
            giong::spawn(async move { tx.send(String::from("cancelled")).await })
        };
        giong::yield_now().await;
        drop(rx);
        cancelled.abort();
        assert_eq!(waiting.await.unwrap().unwrap_err().0, "waiting");
        assert!(cancelled.await.unwrap_err().is_cancelled());
        assert!(tx.is_closed());
        assert!(matches!(
            tx.try_send(String::new()),
            Err(TrySendError::Closed(_))
        ));
        assert_eq!(tx.send(String::from("late")).await.unwrap_err().0, "late");
    });
}

#[test]
fn bounded_receiver_drains_then_sees_the_end() {
    let live = Rc::new(Cell::new(0));
    giong::block_on(async {
        let (tx, mut rx) = local::bounded(4);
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
        assert_eq!(rx.try_recv().err(), Some(TryRecvError::Closed));
        // Values left in a dropped channel are dropped too.
        let (tx, rx) = local::bounded(4);
        tx.try_send(Tracked::new(&live)).unwrap();
        drop(rx);
    });
    assert_eq!(live.get(), 0);
}

#[test]
#[should_panic(expected = "a capacity of at least 1")]
fn bounded_refuses_a_capacity_of_zero() {
    let _ = local::bounded::<u8>(0);
}

/// Many senders on a small channel, with sends cancelled at random points
/// while waiting and after being granted a slot: every value that a send
/// reported sent arrives once, each sender's in order, and nothing leaks.
#[test]
fn bounded_survives_senders_cancelled_at_every_stage() {
    const SENDERS: u32 = 16;
    #[cfg(not(miri))]
    const PER_SENDER: u32 = 300;
    #[cfg(miri)]
    const PER_SENDER: u32 = 20;
    let live = Rc::new(Cell::new(0));
    giong::block_on(async {
        let (tx, mut rx) = local::bounded::<(u32, u32, Tracked)>(3);
        let sent = Rc::new(RefCell::new(vec![Vec::new(); SENDERS as usize]));
        let mut tasks = Vec::new();
        for s in 0..SENDERS {
            let tx = tx.clone();
            let sent = sent.clone();
            let live = live.clone();
            tasks.push(giong::spawn(async move {
                let mut seed = s.wrapping_mul(2_654_435_761) | 1;
                for i in 0..PER_SENDER {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let value = (s, i, Tracked::new(&live));
                    if seed % 4 == 0 {
                        // Sent from a task of its own that is aborted after
                        // a few turns: in line, holding a slot it has not
                        // used yet, or done.
                        let tx = tx.clone();
                        let send = giong::spawn(async move { tx.send(value).await });
                        for _ in 0..seed % 3 {
                            giong::yield_now().await;
                        }
                        send.abort();
                        match send.await {
                            Ok(r) => {
                                r.unwrap();
                                sent.borrow_mut()[s as usize].push(i);
                            }
                            Err(e) => assert!(e.is_cancelled()),
                        }
                    } else {
                        tx.send(value).await.unwrap();
                        sent.borrow_mut()[s as usize].push(i);
                    }
                    if seed % 5 == 0 {
                        giong::yield_now().await;
                    }
                }
            }));
        }
        drop(tx);
        let mut got = vec![Vec::new(); SENDERS as usize];
        let mut n = 0u32;
        loop {
            let item = if n % 3 == 0 {
                match rx.try_recv() {
                    Ok(item) => Some(item),
                    Err(TryRecvError::Empty) => rx.recv().await,
                    Err(TryRecvError::Closed) => None,
                }
            } else {
                rx.recv().await
            };
            let Some((s, i, _tracked)) = item else { break };
            got[s as usize].push(i);
            n += 1;
            if n % 11 == 0 {
                giong::yield_now().await;
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(got, *sent.borrow());
        let total: usize = got.iter().map(Vec::len).sum();
        let all = (SENDERS * PER_SENDER) as usize;
        assert!(total > 0 && total < all, "{total} of {all} sent");
    });
    assert_eq!(live.get(), 0);
}

#[test]
fn a_channel_that_never_makes_a_task_wait_still_lets_other_tasks_run() {
    const N: usize = 10_000;
    giong::block_on(async {
        let ran = Rc::new(Cell::new(false));
        let (tx, mut rx) = local::unbounded();
        for i in 0..N {
            tx.send(i).unwrap();
        }
        let flag = ran.clone();
        giong::spawn(async move { flag.set(true) });
        let mut took = 0;
        while !ran.get() && rx.recv().await.is_some() {
            took += 1;
        }
        assert!(took < N / 10, "the other task waited for {took} receives");

        ran.set(false);
        let (tx, rx) = local::bounded(N);
        let flag = ran.clone();
        giong::spawn(async move { flag.set(true) });
        let mut took = 0;
        while !ran.get() && tx.send(0).await.is_ok() {
            took += 1;
        }
        assert!(took < N / 10, "the other task waited for {took} sends");
        drop(rx);
    });
}

/// A channel that closes wakes every sender that waits. What the waker of one
/// panics with, an application's own, keeps none of the others waiting.
#[test]
fn a_waker_that_panics_keeps_no_other_sender_waiting() {
    struct Panics;
    impl std::task::Wake for Panics {
        fn wake(self: std::sync::Arc<Self>) {
            panic!("this waker panics");
        }
    }
    let waker = std::task::Waker::from(std::sync::Arc::new(Panics));
    let mut cx = std::task::Context::from_waker(&waker);
    giong::block_on(async {
        let (tx, rx) = local::bounded(1);
        tx.try_send(0).unwrap();
        let mut broken = [0, 1].map(|_| Box::pin(tx.send(1)));
        for waits in &mut broken {
            assert!(waits.as_mut().poll(&mut cx).is_pending());
        }
        let last = tx.clone();
        let last = giong::spawn(async move { last.send(2).await.is_err() });
        giong::yield_now().await;
        drop(rx);
        let closed = timeout(Duration::from_secs(20), last)
            .await
            .expect("nobody woke it");
        assert!(closed.unwrap());
    });
}

/// Nor does it hurt whoever drops the last sender and wakes the receiver with
/// it: a task that does so because it panicked aborted the process.
#[test]
fn a_waker_that_panics_is_no_loss_of_the_last_sender() {
    struct Panics;
    impl std::task::Wake for Panics {
        fn wake(self: std::sync::Arc<Self>) {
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
    let waker = std::task::Waker::from(std::sync::Arc::new(Panics));
    let mut cx = std::task::Context::from_waker(&waker);
    giong::block_on(async {
        let (tx, mut rx) = local::unbounded::<()>();
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        unwind(tx).await;
        assert_eq!(rx.recv().await, None);

        let (tx, mut rx) = local::bounded::<()>(1);
        assert!(pin!(rx.recv()).poll(&mut cx).is_pending());
        unwind(tx).await;
        assert_eq!(rx.recv().await, None);
    });
}

/// Panics when dropped, if told to.
struct Value(bool);

impl Drop for Value {
    fn drop(&mut self) {
        if self.0 && !std::thread::panicking() {
            panic!("the destructor of this value panics");
        }
    }
}

/// The receiver goes with the values nobody took. What one of them panics
/// with keeps no sender waiting.
#[test]
fn a_value_that_panics_when_dropped_keeps_no_sender_waiting() {
    giong::block_on(async {
        let (tx, rx) = local::bounded(1);
        assert!(tx.try_send(Value(true)).is_ok());
        let waits = giong::spawn(async move { tx.send(Value(false)).await.is_err() });
        giong::yield_now().await;
        let closes = giong::spawn(async move { drop(rx) });
        assert!(closes.await.unwrap_err().is_panic());
        let closed = timeout(Duration::from_secs(20), waits).await;
        assert!(closed.expect("nobody told the sender").unwrap());
    });
}
