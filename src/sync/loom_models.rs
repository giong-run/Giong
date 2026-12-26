//! Loom models of the waiting primitives: every interleaving and memory
//! ordering outcome loom explores, with real threads, for the handshakes
//! between a task that queues and a thread that wakes it. A lost wake-up
//! leaves `block_on` waiting forever, which loom reports as a deadlock.
//!
//! `RUSTFLAGS="--cfg loom" cargo test --release --lib sync::loom_models`

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use loom::future::block_on;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::thread;

use super::{broadcast, mpsc, watch, Mutex, Notify, RwLock, Semaphore};

fn poll_once<F: Future>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    fut.poll(&mut Context::from_waker(Waker::noop()))
}

// ---------------------------------------------------------------- semaphore

#[test]
fn a_permit_added_on_another_thread_wakes_the_waiter() {
    loom::model(|| {
        let sem = Arc::new(Semaphore::new(0));
        let s = sem.clone();
        let t = thread::spawn(move || s.add_permits(1));
        block_on(async {
            sem.acquire().await.unwrap().forget();
        });
        t.join().unwrap();
        assert_eq!(sem.available_permits(), 0);
    });
}

#[test]
fn two_threads_take_turns_with_one_permit() {
    loom::model(|| {
        let sem = Arc::new(Semaphore::new(1));
        let inside = Arc::new(AtomicUsize::new(0));
        let (s, i) = (sem.clone(), inside.clone());
        let t = thread::spawn(move || {
            block_on(async {
                let _p = s.acquire().await.unwrap();
                assert_eq!(i.fetch_add(1, Ordering::SeqCst), 0);
                i.fetch_sub(1, Ordering::SeqCst);
            })
        });
        block_on(async {
            let _p = sem.acquire().await.unwrap();
            assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
            inside.fetch_sub(1, Ordering::SeqCst);
        });
        t.join().unwrap();
        assert_eq!(sem.available_permits(), 1);
    });
}

/// A waiter dropped while a permit is handed to it: the permit is either
/// never given (it left the queue first) or given back. None is lost.
#[test]
fn a_waiter_dropped_while_it_is_served_loses_no_permit() {
    loom::model(|| {
        let sem = Arc::new(Semaphore::new(0));
        let s = sem.clone();
        {
            let mut acquire = pin!(sem.acquire());
            assert!(poll_once(acquire.as_mut()).is_pending());
            let t = thread::spawn(move || s.add_permits(1));
            // Dropped here, racing the release.
            drop(acquire);
            t.join().unwrap();
        }
        assert_eq!(sem.available_permits(), 1);
    });
}

#[test]
fn close_wakes_a_waiter_on_another_thread() {
    loom::model(|| {
        let sem = Arc::new(Semaphore::new(0));
        let s = sem.clone();
        let t = thread::spawn(move || s.close());
        let got = block_on(async { sem.acquire().await.map(|p| p.forget()) });
        assert!(got.is_err());
        t.join().unwrap();
    });
}

// -------------------------------------------------------- mutex and rwlock

#[test]
fn a_mutex_released_on_another_thread_is_handed_over() {
    loom::model(|| {
        let m = Arc::new(Mutex::new(0));
        let m2 = m.clone();
        let t = thread::spawn(move || {
            block_on(async {
                *m2.lock().await += 1;
            })
        });
        block_on(async {
            *m.lock().await += 1;
        });
        t.join().unwrap();
        assert_eq!(*m.try_lock().unwrap(), 2);
    });
}

#[test]
fn a_writer_waits_for_a_reader_on_another_thread() {
    loom::model(|| {
        let l = Arc::new(RwLock::new(0));
        let l2 = l.clone();
        let t = thread::spawn(move || {
            block_on(async {
                let r = l2.read().await;
                assert!(*r == 0 || *r == 1);
            })
        });
        block_on(async {
            *l.write().await = 1;
        });
        t.join().unwrap();
        assert_eq!(*l.try_read().unwrap(), 1);
    });
}

// ------------------------------------------------------------------- notify

#[test]
fn notify_one_from_another_thread_is_not_lost() {
    loom::model(|| {
        let n = Arc::new(Notify::new());
        let n2 = n.clone();
        let t = thread::spawn(move || n2.notify_one());
        block_on(n.notified());
        t.join().unwrap();
    });
}

/// The pattern `Notify` documents: make the future, check, await. A
/// `notify_waiters` after the check is never lost.
#[test]
fn notify_waiters_after_the_check_is_not_lost() {
    loom::model(|| {
        let n = Arc::new(Notify::new());
        let flag = Arc::new(AtomicUsize::new(0));
        let (n2, f2) = (n.clone(), flag.clone());
        let t = thread::spawn(move || {
            f2.store(1, Ordering::SeqCst);
            n2.notify_waiters();
        });
        block_on(async {
            loop {
                let notified = n.notified();
                if flag.load(Ordering::SeqCst) == 1 {
                    break;
                }
                notified.await;
            }
        });
        t.join().unwrap();
    });
}

/// A future woken by `notify_one` and dropped before it saw it passes the
/// notification to the next waiter.
#[test]
fn a_dropped_waiter_passes_notify_one_on() {
    loom::model(|| {
        let n = Arc::new(Notify::new());
        let n2 = n.clone();
        let mut first = Box::pin(n.notified());
        assert!(poll_once(first.as_mut()).is_pending());
        let t = thread::spawn(move || n2.notify_one());
        drop(first);
        block_on(n.notified());
        t.join().unwrap();
    });
}

/// A `notify_one` that runs while a `notify_waiters` is between counting
/// its generation and taking the lock does not spend itself on a waiter
/// that call has already notified: it goes to a waiter that came after, or
/// is kept as a permit.
#[test]
fn notify_one_is_not_spent_on_a_waiter_notify_waiters_already_woke() {
    loom::model(|| {
        let n = Arc::new(Notify::new());
        let n2 = n.clone();
        let mut early = Box::pin(n.notified());
        assert!(poll_once(early.as_mut()).is_pending());
        let t = thread::spawn(move || n2.notify_waiters());
        let mut late = Box::pin(n.notified());
        let late_done = poll_once(late.as_mut()).is_ready();
        n.notify_one();
        t.join().unwrap();
        assert!(poll_once(early.as_mut()).is_ready());
        // `late` was made either before `notify_waiters` counted (which
        // then wakes it) or after (then `notify_one` is its, or a permit).
        assert!(late_done || poll_once(late.as_mut()).is_ready());
    });
}

// -------------------------------------------------------- watch, broadcast

#[test]
fn a_watch_value_sent_from_another_thread_is_seen() {
    loom::model(|| {
        let (tx, mut rx) = watch::channel(0);
        let t = thread::spawn(move || tx.send(1));
        block_on(async {
            while *rx.borrow_and_update() != 1 {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
        assert_eq!(*rx.borrow(), 1);
        t.join().unwrap();
    });
}

#[test]
fn a_broadcast_value_sent_from_another_thread_arrives() {
    loom::model(|| {
        let (tx, mut rx) = broadcast::channel(1);
        let t = thread::spawn(move || {
            tx.send(7).unwrap();
        });
        let got = block_on(rx.recv());
        assert_eq!(got, Ok(7));
        t.join().unwrap();
    });
}

#[test]
fn a_broadcast_sender_dropped_on_another_thread_closes_the_channel() {
    loom::model(|| {
        let (tx, mut rx) = broadcast::channel::<u8>(1);
        let t = thread::spawn(move || drop(tx));
        let got = block_on(rx.recv());
        assert_eq!(got, Err(broadcast::RecvError::Closed));
        t.join().unwrap();
    });
}

// ------------------------------------------------------------ mpsc channels
//
// A receiver that took every queued value stores its waker at once and
// marks the channel armed; its next receive then waits without the lock
// while the flag is set (`mpsc::Armed`). These check that a value sent, or
// the last sender dropped, on another thread while the receiver is armed,
// arming or reading the flag still wakes it.

#[test]
fn an_unbounded_value_sent_from_another_thread_wakes_an_armed_receiver() {
    loom::model(|| {
        let (tx, mut rx) = mpsc::unbounded::<u8>();
        tx.send(1).unwrap();
        let t = thread::spawn(move || {
            tx.send(2).unwrap();
        });
        block_on(async {
            assert_eq!(rx.recv().await, Some(1));
            assert_eq!(rx.recv().await, Some(2));
            assert_eq!(rx.recv().await, None);
        });
        t.join().unwrap();
    });
}

#[test]
fn an_unbounded_sender_dropped_on_another_thread_ends_an_armed_wait() {
    loom::model(|| {
        let (tx, mut rx) = mpsc::unbounded::<u8>();
        tx.send(1).unwrap();
        let t = thread::spawn(move || drop(tx));
        block_on(async {
            assert_eq!(rx.recv().await, Some(1));
            assert_eq!(rx.recv().await, None);
        });
        t.join().unwrap();
    });
}

#[test]
fn a_bounded_value_sent_from_another_thread_wakes_an_armed_receiver() {
    loom::model(|| {
        let (tx, mut rx) = mpsc::bounded::<u8>(1);
        tx.try_send(1).unwrap();
        let t = thread::spawn(move || {
            block_on(tx.send(2)).unwrap();
        });
        block_on(async {
            assert_eq!(rx.recv().await, Some(1));
            assert_eq!(rx.recv().await, Some(2));
            assert_eq!(rx.recv().await, None);
        });
        t.join().unwrap();
    });
}

#[test]
fn a_bounded_sender_dropped_on_another_thread_ends_an_armed_wait() {
    loom::model(|| {
        let (tx, mut rx) = mpsc::bounded::<u8>(1);
        tx.try_send(1).unwrap();
        let t = thread::spawn(move || drop(tx));
        block_on(async {
            assert_eq!(rx.recv().await, Some(1));
            assert_eq!(rx.recv().await, None);
        });
        t.join().unwrap();
    });
}

/// Two senders in line, and the first gives up while the receiver makes
/// room on another thread: whether it was granted the slot or had left by
/// then, the second one gets it.
#[test]
fn a_bounded_send_dropped_while_it_is_served_passes_its_slot_on() {
    loom::model(|| {
        let (tx, mut rx) = mpsc::bounded(1);
        tx.try_send(0).unwrap();
        let mut first = Box::pin(tx.send(1));
        assert!(poll_once(first.as_mut()).is_pending());
        let mut second = Box::pin(tx.send(2));
        assert!(poll_once(second.as_mut()).is_pending());
        let t = thread::spawn(move || {
            assert_eq!(rx.try_recv(), Ok(0));
            rx
        });
        drop(first);
        block_on(second).unwrap();
        let mut rx = t.join().unwrap();
        assert_eq!(rx.try_recv(), Ok(2));
    });
}
