//! Executor behaviour: spawning, joining, panics, aborts, fairness.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use giong::time::sleep;

#[test]
fn block_on_returns_value() {
    assert_eq!(giong::block_on(async { 6 * 7 }), 42);
}

#[test]
fn block_on_can_borrow_from_the_stack() {
    let mut counter = 0;
    giong::block_on(async {
        giong::yield_now().await;
        counter += 1;
    });
    assert_eq!(counter, 1);
}

#[test]
fn spawn_and_join() {
    let out = giong::block_on(async {
        let a = giong::spawn(async { 1 });
        let b = giong::spawn(async {
            giong::yield_now().await;
            2
        });
        a.await.unwrap() + b.await.unwrap()
    });
    assert_eq!(out, 3);
}

#[test]
fn tasks_are_not_send_and_can_share_rc() {
    let total = giong::block_on(async {
        let shared = Rc::new(RefCell::new(Vec::new()));
        let mut handles = Vec::new();
        for i in 0..100 {
            let shared = shared.clone();
            handles.push(giong::spawn(async move {
                giong::yield_now().await;
                shared.borrow_mut().push(i);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let sum: i32 = shared.borrow().iter().sum();
        sum
    });
    assert_eq!(total, 4950);
}

#[test]
#[cfg_attr(miri, ignore = "minutes long under Miri")]
fn many_tasks() {
    let n = giong::block_on(async {
        let counter = Rc::new(Cell::new(0u32));
        let handles: Vec<_> = (0..20_000)
            .map(|_| {
                let counter = counter.clone();
                giong::spawn(async move {
                    giong::yield_now().await;
                    counter.set(counter.get() + 1);
                })
            })
            .collect();
        for h in handles {
            h.await.unwrap();
        }
        counter.get()
    });
    assert_eq!(n, 20_000);
}

#[test]
fn panic_in_task_is_reported_and_does_not_kill_the_worker() {
    let (first, second) = giong::block_on(async {
        let bad = giong::spawn(async {
            giong::yield_now().await;
            panic!("boom");
        });
        let first = bad.await;
        // The worker is still alive and able to run more tasks.
        let second = giong::spawn(async { 7 }).await;
        (first, second)
    });
    let err = first.unwrap_err();
    assert!(err.is_panic());
    let payload = err.try_into_panic().unwrap();
    assert_eq!(*payload.downcast_ref::<&str>().unwrap(), "boom");
    assert_eq!(second.unwrap(), 7);
}

#[test]
#[should_panic(expected = "main exploded")]
fn panic_in_main_future_propagates() {
    giong::block_on(async {
        giong::yield_now().await;
        panic!("main exploded");
    });
}

#[test]
fn abort_cancels_a_task_and_runs_its_destructors() {
    struct SetOnDrop(Rc<Cell<bool>>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let dropped = Rc::new(Cell::new(false));
    let flag = dropped.clone();
    let result = giong::block_on(async move {
        let guard = SetOnDrop(flag);
        let handle = giong::spawn(async move {
            let _guard = guard;
            sleep(Duration::from_secs(3600)).await;
            1
        });
        giong::yield_now().await;
        handle.abort();
        handle.await
    });
    assert!(result.unwrap_err().is_cancelled());
    assert!(dropped.get());
}

/// A task on another worker aborted after its future was made and before it
/// was polled: it has no waker yet for the abort to call, and must see the
/// abort by itself.
#[test]
fn a_remote_task_aborted_before_its_first_poll_never_runs() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    giong::block_on(async {
        // 1: the future was made. 2: it was polled.
        let step = Arc::new(AtomicU32::new(0));
        let seen = step.clone();
        // This very worker, so that the steps come in a known order: the
        // future is made between two turns, and polled after this task.
        let handle = giong::handle().spawn_on(0, move || {
            seen.store(1, Ordering::SeqCst);
            async move {
                seen.store(2, Ordering::SeqCst);
                std::future::pending::<()>().await
            }
        });
        while step.load(Ordering::SeqCst) == 0 {
            giong::yield_now().await;
        }
        assert_eq!(step.load(Ordering::SeqCst), 1);
        handle.abort();
        let out = giong::time::timeout(Duration::from_secs(20), handle).await;
        assert!(out.expect("the abort was lost").unwrap_err().is_cancelled());
        assert_eq!(step.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn abort_after_completion_is_a_noop() {
    giong::block_on(async {
        let handle = giong::spawn(async { 5 });
        giong::yield_now().await;
        giong::yield_now().await;
        assert!(handle.is_finished());
        handle.abort();
        assert_eq!(handle.await.unwrap(), 5);
    });
}

#[test]
fn detached_tasks_are_dropped_when_the_runtime_ends() {
    struct SetOnDrop(Rc<Cell<bool>>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    let dropped = Rc::new(Cell::new(false));
    let flag = dropped.clone();
    giong::block_on(async move {
        let guard = SetOnDrop(flag);
        giong::spawn(async move {
            let _guard = guard;
            sleep(Duration::from_secs(3600)).await;
        });
        giong::yield_now().await;
    });
    assert!(dropped.get());
}

/// An `async` block that borrows its own local across an `.await` is pinned
/// in its task: a cancelled task drops it where it was polled, so the borrow
/// still points at the local when the destructors run.
#[test]
fn a_cancelled_task_drops_its_future_where_it_was_pinned() {
    struct Local(Rc<Cell<usize>>);
    impl Drop for Local {
        fn drop(&mut self) {
            self.0.set(self as *const Local as usize);
        }
    }
    struct Borrow<'a>(&'a Local, Rc<Cell<usize>>);
    impl Drop for Borrow<'_> {
        fn drop(&mut self) {
            self.1.set(self.0 as *const Local as usize);
        }
    }
    async fn task(local_at: Rc<Cell<usize>>, borrowed: Rc<Cell<usize>>) {
        let local = Local(local_at);
        let _borrow = Borrow(&local, borrowed);
        sleep(Duration::from_secs(3600)).await;
    }

    // Cancelled by `abort`, and by the end of the runtime.
    for abort in [true, false] {
        let (local_at, borrowed) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (l, b) = (local_at.clone(), borrowed.clone());
        giong::block_on(async move {
            let handle = giong::spawn(task(l, b));
            giong::yield_now().await;
            if abort {
                handle.abort();
                assert!(handle.await.unwrap_err().is_cancelled());
            }
        });
        assert_ne!(local_at.get(), 0);
        assert_eq!(borrowed.get(), local_at.get(), "abort: {abort}");
    }
}

#[test]
fn yield_now_lets_other_tasks_run() {
    let order = giong::block_on(async {
        let log = Rc::new(RefCell::new(Vec::new()));
        let l = log.clone();
        let other = giong::spawn(async move {
            l.borrow_mut().push("other");
        });
        log.borrow_mut().push("main-before");
        giong::yield_now().await;
        log.borrow_mut().push("main-after");
        other.await.unwrap();
        let order = log.borrow().clone();
        order
    });
    assert_eq!(order, vec!["main-before", "other", "main-after"]);
}

#[test]
fn runtimes_can_run_one_after_another_on_the_same_thread() {
    for i in 0..5 {
        let out = giong::block_on(async move {
            sleep(Duration::from_millis(1)).await;
            giong::spawn(async move { i * 2 }).await.unwrap()
        });
        assert_eq!(out, i * 2);
    }
}

#[test]
fn no_leaks_after_tasks_finish() {
    giong::block_on(async {
        for _ in 0..100 {
            giong::spawn(async { giong::yield_now().await })
                .await
                .unwrap();
        }
        let stats = giong::observe::worker_stats();
        assert_eq!(stats.tasks, 0, "{stats:?}");
        assert_eq!(stats.timers, 0, "{stats:?}");
        assert_eq!(stats.tracked_ops, 0, "{stats:?}");
    });
}

#[test]
fn io_completes_while_another_task_keeps_yielding() {
    // A worker with a runnable task never sleeps in the kernel: it only
    // exchanges work with it between batches. With io-uring 0.7.0 to 0.7.14
    // that exchange did not collect completions on a ring that defers task
    // work, so I/O hung for as long as any task kept yielding, and
    // spin_before_park spun forever. The CI job that builds with the minimal
    // versions of the dependencies runs this test.
    for spin in [false, true] {
        let mut builder = giong::Builder::new();
        if spin {
            builder = builder.spin_before_park(Duration::from_micros(200));
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let echo = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).unwrap();
            stream.write_all(&buf).unwrap();
        });
        builder
            .block_on(async move {
                let stop = Rc::new(Cell::new(false));
                if !spin {
                    let stop = stop.clone();
                    giong::spawn(async move {
                        while !stop.get() {
                            giong::yield_now().await;
                        }
                    });
                }
                let round_trip = async {
                    let stream = giong::net::TcpStream::connect(addr).await.unwrap();
                    stream.write_all(b"ping".to_vec()).await.0.unwrap();
                    let mut got = Vec::new();
                    while got.len() < 4 {
                        let data = stream.recv().await.unwrap();
                        assert!(!data.is_empty(), "closed early");
                        got.extend_from_slice(&data);
                    }
                    got
                };
                let got = giong::time::timeout(Duration::from_secs(10), round_trip).await;
                stop.set(true);
                assert_eq!(
                    got.as_deref().ok(),
                    Some(&b"ping"[..]),
                    "spin_before_park: {spin}"
                );
            })
            .unwrap();
        echo.join().unwrap();
    }
}

#[test]
fn giong_calls_outside_a_runtime_panic_with_their_code() {
    let payload = std::panic::catch_unwind(giong::handle).unwrap_err();
    let message = payload.downcast_ref::<String>().unwrap();
    assert!(message.starts_with("GIONG-E0011: "), "{message}");
    assert!(message.contains("docs/errors/E0011.md"), "{message}");
}

#[test]
fn block_on_inside_a_runtime_panics_with_its_code() {
    giong::block_on(async {
        let payload = std::panic::catch_unwind(|| giong::block_on(async {})).unwrap_err();
        let message = payload.downcast_ref::<String>().unwrap();
        assert!(message.starts_with("GIONG-E0012: "), "{message}");
        // The runtime that was already running carries on.
        sleep(Duration::from_millis(1)).await;
    });
}

/// Many spawns in a row reuse waker states, and every task still gets its
/// own wake-ups.
#[test]
fn reused_task_states_wake_the_right_task() {
    giong::block_on(async {
        for round in 0..50u64 {
            let mut handles = Vec::new();
            for i in 0..20u64 {
                handles.push(giong::spawn(async move {
                    for _ in 0..(i % 3) {
                        giong::yield_now().await;
                    }
                    sleep(Duration::from_millis(i % 2)).await;
                    round * 100 + i
                }));
            }
            for (i, h) in handles.into_iter().enumerate() {
                assert_eq!(h.await.unwrap(), round * 100 + i as u64);
            }
        }
    });
}

/// Finishes at once, and panics when dropped.
struct PanicsWhenDropped;

impl std::future::Future for PanicsWhenDropped {
    type Output = u32;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<u32> {
        std::task::Poll::Ready(7)
    }
}

impl Drop for PanicsWhenDropped {
    fn drop(&mut self) {
        panic!("drop panic (expected by this test)");
    }
}

#[test]
fn a_future_that_panics_while_dropped_after_finishing_is_a_panic_not_a_cancel() {
    giong::block_on(async {
        let local = giong::spawn(PanicsWhenDropped).await;
        assert!(
            matches!(&local, Err(e) if e.is_panic()),
            "spawn: {:?}",
            local.as_ref().map_err(|e| e.is_panic())
        );
        let remote = giong::handle().spawn_on(0, || PanicsWhenDropped).await;
        assert!(
            matches!(&remote, Err(e) if e.is_panic()),
            "spawn_on: {:?}",
            remote.as_ref().map_err(|e| e.is_panic())
        );
    });
}

/// A value aligned to 64 bytes: the handle finds its task's result slot
/// from the task's own alignment, not a fixed offset.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(align(64))]
struct Aligned([u8; 64]);

#[test]
fn results_of_any_alignment_reach_their_handles() {
    giong::block_on(async {
        let small = giong::spawn(async { 7u8 });
        let aligned = giong::spawn(async {
            // Held across an await, so that the future itself is aligned
            // to 64 bytes too.
            let held = Aligned([3; 64]);
            giong::yield_now().await;
            held
        });
        let unit = giong::spawn(async {});
        assert_eq!(aligned.await.unwrap(), Aligned([3; 64]));
        assert_eq!(small.await.unwrap(), 7);
        unit.await.unwrap();
    });
}

/// Counts its drops.
struct Counted(Rc<Cell<usize>>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn a_result_nobody_awaits_is_dropped_once() {
    let drops = Rc::new(Cell::new(0));
    giong::block_on({
        let drops = drops.clone();
        async move {
            // The handle is dropped after the task finished, its result
            // still in the slot.
            let finished = giong::spawn({
                let drops = drops.clone();
                async move { Counted(drops) }
            });
            while !finished.is_finished() {
                giong::yield_now().await;
            }
            drop(finished);
            assert_eq!(drops.get(), 1);
            // Dropped before the task finishes: the task drops it.
            drop(giong::spawn({
                let drops = drops.clone();
                async move { Counted(drops) }
            }));
            // Awaited: dropped by whoever took it.
            let taken = giong::spawn({
                let drops = drops.clone();
                async move { Counted(drops) }
            })
            .await
            .unwrap();
            drop(taken);
            for _ in 0..4 {
                giong::yield_now().await;
            }
            assert_eq!(drops.get(), 3);
        }
    });
    assert_eq!(drops.get(), 3);
}

#[test]
fn a_handle_polled_by_another_task_wakes_the_last_one() {
    // The handle keeps one waker, replaced when another task polls it.
    giong::block_on(async {
        let (tx, rx) = giong::sync::oneshot::channel::<()>();
        let target = Rc::new(RefCell::new(Some(giong::spawn(async move {
            let _ = rx.await;
            5u32
        }))));
        let first = giong::spawn({
            let target = target.clone();
            async move {
                // Polls the handle once, then lets it go.
                std::future::poll_fn(|cx| {
                    let mut handle = target.borrow_mut();
                    let pending = std::pin::Pin::new(handle.as_mut().unwrap()).poll(cx);
                    assert!(pending.is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
            }
        });
        first.await.unwrap();
        let second = giong::spawn({
            let target = target.clone();
            async move {
                let handle = target.borrow_mut().take().unwrap();
                handle.await.unwrap()
            }
        });
        giong::yield_now().await;
        tx.send(()).unwrap();
        assert_eq!(second.await.unwrap(), 5);
    });
}

/// The turn of the event loop a task runs in.
fn tick() -> u64 {
    giong::handle().pulse(giong::worker_id()).ticks
}

/// `spawn_at_turn_end`'s task runs in the same turn, after the batch's
/// other tasks; a plain spawn's runs in the next turn. Without
/// `Builder::lifo_slot`: the plain spawn is the only task its spawner's
/// poll queues, so the slot could poll it right after its spawner. (It
/// does not here, as `a` and `b` were spawned together and `b` is still
/// waiting, but that is the slot's rule, not what this test is about.)
#[test]
fn a_task_spawned_for_the_turn_end_runs_after_the_batch_in_the_same_turn() {
    let log: Rc<RefCell<Vec<(&str, u64)>>> = Rc::default();
    let l = log.clone();
    let rt = giong::Builder::new().lifo_slot(false);
    rt.block_on(async move {
        let (l1, l2) = (l.clone(), l.clone());
        let a = giong::spawn(async move {
            let l3 = l1.clone();
            let late =
                giong::spawn_at_turn_end(async move { l3.borrow_mut().push(("late", tick())) });
            let l4 = l1.clone();
            let plain = giong::spawn(async move { l4.borrow_mut().push(("plain", tick())) });
            l1.borrow_mut().push(("a", tick()));
            late.await.unwrap();
            plain.await.unwrap();
        });
        let b = giong::spawn(async move { l2.borrow_mut().push(("b", tick())) });
        a.await.unwrap();
        b.await.unwrap();
    })
    .unwrap();
    let log = log.borrow();
    let names: Vec<&str> = log.iter().map(|e| e.0).collect();
    assert_eq!(names, ["a", "b", "late", "plain"], "{log:?}");
    assert_eq!(log[2].1, log[0].1, "late in a's turn: {log:?}");
    assert!(log[3].1 > log[0].1, "plain in a later turn: {log:?}");
}

/// `yield_to_turn_end` resumes after the batch's other tasks, in the same
/// turn; at the batch's end already, or outside a task, it returns at once.
#[test]
fn yield_to_turn_end_resumes_after_the_batch_in_the_same_turn() {
    let log: Rc<RefCell<Vec<(&str, u64)>>> = Rc::default();
    let l = log.clone();
    giong::block_on(async move {
        let (l1, l2) = (l.clone(), l.clone());
        let a = giong::spawn(async move {
            l1.borrow_mut().push(("a1", tick()));
            giong::yield_to_turn_end().await;
            l1.borrow_mut().push(("a2", tick()));
            // At the end already: no further wait.
            giong::yield_to_turn_end().await;
            l1.borrow_mut().push(("a3", tick()));
        });
        let b = giong::spawn(async move { l2.borrow_mut().push(("b", tick())) });
        a.await.unwrap();
        b.await.unwrap();
    });
    let log = log.borrow();
    let names: Vec<&str> = log.iter().map(|e| e.0).collect();
    assert_eq!(names, ["a1", "b", "a2", "a3"], "{log:?}");
    assert!(log.iter().all(|e| e.1 == log[0].1), "one turn: {log:?}");
}

/// A task aborted while it waits for the turn's end is never polled, and
/// what it holds is dropped; one still waiting, or parked after it ran,
/// when the runtime ends is dropped with the rest.
#[test]
fn a_task_left_for_the_turn_end_can_be_aborted_or_dropped() {
    struct SetOnDrop(Rc<Cell<bool>>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    let (ran, dropped, parked) = (
        Rc::new(Cell::new(false)),
        Rc::new(Cell::new(false)),
        Rc::new(Cell::new(false)),
    );
    let (r, d, p) = (ran.clone(), dropped.clone(), parked.clone());
    let result = giong::block_on(async move {
        giong::spawn(async move {
            let guard = SetOnDrop(d);
            let aborted = giong::spawn_at_turn_end(async move {
                let _guard = guard;
                r.set(true);
            });
            aborted.abort();
            let guard = SetOnDrop(p);
            // Detached: runs at the batch's end and parks for good.
            drop(giong::spawn_at_turn_end(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            }));
            aborted.await
        })
        .await
        .unwrap()
    });
    assert!(result.unwrap_err().is_cancelled());
    assert!(!ran.get(), "an aborted task is not polled");
    assert!(dropped.get());
    assert!(parked.get(), "dropped when the runtime ends");
}

/// Many live tasks, woken in a shuffled order (as their I/O completes): a
/// worker with this many tasks prefetches the ones it polls next, which
/// must not change what runs or in which order. Some tasks end, some are
/// aborted, and new ones take their slots while wake-ups for them wait in
/// the queue.
#[test]
fn many_tasks_woken_in_any_order_run_in_the_order_of_their_wake_ups() {
    wake_many_tasks_in_a_shuffled_order(giong::Builder::new(), true);
}

/// The same with [`giong::Builder::max_send_delay`], whose turns watch for
/// long polls in a copy of the batch loop of their own.
#[test]
fn many_tasks_woken_in_any_order_keep_their_order_with_max_send_delay() {
    wake_many_tasks_in_a_shuffled_order(
        giong::Builder::new().max_send_delay(std::time::Duration::from_millis(1)),
        true,
    );
}

/// `exact`: the tasks must run in the order of their wake-ups. Without it,
/// some may be left to the end of the turn (`short_polls_first` leaves a
/// task there when a poll of it measured long, as one interrupted on a busy
/// machine can): each task still runs once a round, and those that were not
/// left keep their order, as do those that were.
fn wake_many_tasks_in_a_shuffled_order(builder: giong::Builder, exact: bool) {
    // 600 under Miri, still past the 256 slots at which an x86-64 worker
    // prefetches (runtime::MANY_TASKS_SLOTS); 3,000 took 3 to 6 minutes a
    // test there.
    const TASKS: usize = if cfg!(miri) { 600 } else { 3_000 };
    let polls = builder.block_on(async {
        let wakers: Rc<RefCell<Vec<Option<std::task::Waker>>>> =
            Rc::new(RefCell::new(vec![None; TASKS]));
        let order = Rc::new(RefCell::new(Vec::new()));
        let round = Rc::new(Cell::new(0u32));
        let mut handles = Vec::new();
        for id in 0..TASKS {
            let (wakers, order, round) = (wakers.clone(), order.clone(), round.clone());
            handles.push(giong::spawn(async move {
                for r in 1..=3u32 {
                    std::future::poll_fn(|cx| {
                        if round.get() >= r {
                            return std::task::Poll::Ready(());
                        }
                        wakers.borrow_mut()[id] = Some(cx.waker().clone());
                        std::task::Poll::Pending
                    })
                    .await;
                    order.borrow_mut().push(id);
                }
            }));
        }
        while wakers.borrow().iter().any(Option::is_none) {
            giong::yield_now().await;
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut expected = Vec::new();
        for r in 1..=3u32 {
            let mut ids: Vec<usize> = (0..TASKS).collect();
            for i in (1..TASKS).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                ids.swap(i, (seed % (i as u64 + 1)) as usize);
            }
            // Abort every 97th task before it runs, while its wake-up
            // waits in the queue.
            round.set(r);
            for &id in &ids {
                if let Some(w) = wakers.borrow_mut()[id].take() {
                    w.wake();
                }
            }
            for &id in &ids {
                if id % 97 == 0 && r == 2 {
                    handles[id].abort();
                } else if r < 2 || id % 97 != 0 {
                    expected.push(id);
                }
            }
            // Tasks spawned now take the aborted ones' slots once those go.
            let extra: Vec<_> = (0..50).map(|_| giong::spawn(async {})).collect();
            order.borrow_mut().clear();
            let want = expected.len();
            while order.borrow().len() < want {
                giong::yield_now().await;
            }
            if exact {
                assert_eq!(*order.borrow(), expected, "round {r}");
            } else {
                let place: std::collections::HashMap<usize, usize> = expected
                    .iter()
                    .enumerate()
                    .map(|(i, &id)| (id, i))
                    .collect();
                let got: Vec<usize> = order.borrow().iter().map(|id| place[id]).collect();
                let mut sorted = got.clone();
                sorted.sort_unstable();
                assert!(
                    sorted.iter().copied().eq(0..want),
                    "round {r}: lost or repeated tasks"
                );
                let descents = got.windows(2).filter(|w| w[0] > w[1]).count();
                assert!(descents <= 1, "round {r}: {descents} places out of order");
            }
            expected.clear();
            for h in extra {
                h.await.unwrap();
            }
            while wakers
                .borrow()
                .iter()
                .enumerate()
                .any(|(id, w)| w.is_none() && r < 3 && (r < 2 || id % 97 != 0))
            {
                giong::yield_now().await;
            }
        }
        let mut done = 0;
        for h in handles {
            if h.await.is_ok() {
                done += 1;
            }
        }
        done
    });
    assert_eq!(polls.unwrap(), TASKS - TASKS.div_ceil(97));
}

/// With `short_polls_first`, many tasks with short polls keep the order of
/// their wake-ups: only a poll measured long moves a task, to the end of the
/// turn.
#[test]
fn many_tasks_woken_in_any_order_keep_their_order_with_short_polls_first() {
    wake_many_tasks_in_a_shuffled_order(giong::Builder::new().short_polls_first(true), false);
}

/// One task that takes 300 us of CPU per poll and three that take almost
/// none, each yielding after every poll, six times. Without
/// `short_polls_first` each turn polls them in order of spawn, so the short
/// ones finish together with the long one, after its sixth poll. With it,
/// the long one waits for the short ones once its first poll has been
/// measured, and the short ones that woke during a long poll run before
/// the next: they are done before its fourth poll, and it still runs once
/// per turn.
#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(miri, ignore = "every poll takes longer than 50 us under Miri")]
fn short_polls_first_polls_a_long_task_after_the_short_ones() {
    fn log(builder: giong::Builder) -> Vec<usize> {
        builder
            .block_on(async {
                let log = Rc::new(RefCell::new(Vec::new()));
                let mut handles = Vec::new();
                for id in 0..4usize {
                    let log = log.clone();
                    handles.push(giong::spawn(async move {
                        for _ in 0..6 {
                            if id == 0 {
                                let t = std::time::Instant::now();
                                while t.elapsed() < std::time::Duration::from_micros(300) {
                                    std::hint::spin_loop();
                                }
                            }
                            log.borrow_mut().push(id);
                            giong::yield_now().await;
                        }
                    }));
                }
                for h in handles {
                    h.await.unwrap();
                }
                let log = log.borrow().clone();
                log
            })
            .unwrap()
    }
    let fifo = log(giong::Builder::new());
    assert!(fifo.chunks(4).all(|t| t == [0, 1, 2, 3]), "{fifo:?}");
    // A short task's poll that the thread spends preempted (a busy runner,
    // ThreadSanitizer on arm64) takes over 50 us and is ranked long, as it
    // should be, and then waits behind the long task: once seen in the merge
    // queue as [0, 1, 2, 3, 1, 2, 3, 0, 1, 2, 3, 1, 2, 3, 0, 1, 3, 1, 3, 2, 0,
    // 2, 0, 0]. So the order has to hold in one of three runs; FIFO order,
    // the failure this test is for, holds it in none.
    let mut runs = Vec::new();
    for _ in 0..3 {
        let short = log(giong::Builder::new().short_polls_first(true));
        assert_eq!(short.len(), 24, "{short:?}");
        assert_eq!(short[..4], [0, 1, 2, 3], "{short:?}");
        let fourth_long = short
            .iter()
            .enumerate()
            .filter(|&(_, &id)| id == 0)
            .nth(3)
            .unwrap()
            .0;
        let last_short = short.iter().rposition(|&id| id != 0).unwrap();
        if last_short < fourth_long {
            return;
        }
        runs.push(short);
    }
    panic!("short polls did not come first in any of three runs: {runs:?}");
}

/// A waker lives in its task's block: one kept after the task finished, and
/// after its runtime is gone, can still be woken and dropped, on any thread.
#[test]
fn a_waker_outlives_its_task_and_its_runtime() {
    let kept: std::sync::Arc<std::sync::Mutex<Vec<std::task::Waker>>> = Default::default();
    {
        let kept = kept.clone();
        giong::block_on(async move {
            let mut handles = Vec::new();
            for _ in 0..64 {
                let kept = kept.clone();
                handles.push(giong::spawn(async move {
                    let mut once = false;
                    std::future::poll_fn(|cx| {
                        kept.lock().unwrap().push(cx.waker().clone());
                        if once {
                            std::task::Poll::Ready(())
                        } else {
                            once = true;
                            cx.waker().wake_by_ref();
                            std::task::Poll::Pending
                        }
                    })
                    .await
                }));
            }
            for h in handles {
                h.await.unwrap();
            }
        });
    }
    let wakers = std::mem::take(&mut *kept.lock().unwrap());
    assert_eq!(wakers.len(), 128);
    let (here, there) = wakers.split_at(64);
    let there = there.to_vec();
    std::thread::spawn(move || {
        for w in there {
            w.wake_by_ref();
            w.wake();
        }
    })
    .join()
    .unwrap();
    for w in here {
        w.wake_by_ref();
    }
}

/// A join handle that outlives its runtime, with no waker of its task ever
/// cloned, frees the task's block without touching the gone worker's state:
/// the last reference is the handle's, not a waker's. One task finished
/// before the runtime went, one never did.
#[test]
fn a_join_handle_outlives_its_runtime_without_any_waker() {
    let (done, pending) = giong::block_on(async {
        let done = giong::spawn(async { 7u32 });
        let pending = giong::spawn(std::future::pending::<u32>());
        // Both polled once: `done` finished, `pending` waits for good,
        // and neither cloned the waker of its poll.
        giong::yield_now().await;
        assert!(done.is_finished());
        assert!(!pending.is_finished());
        (done, pending)
    });
    // The runtime is gone; each handle is its block's last reference.
    drop(done);
    drop(pending);
}

/// A waker kept after its task finished does not wake the task that takes
/// the finished task's slot next.
#[test]
fn a_stale_waker_does_not_wake_the_next_task_in_its_slot() {
    giong::block_on(async {
        let stale: Rc<RefCell<Option<std::task::Waker>>> = Rc::default();
        let s = stale.clone();
        giong::spawn(std::future::poll_fn(move |cx| {
            *s.borrow_mut() = Some(cx.waker().clone());
            std::task::Poll::Ready(())
        }))
        .await
        .unwrap();
        let polls = Rc::new(Cell::new(0));
        let p = polls.clone();
        let next = giong::spawn(std::future::poll_fn(move |_| {
            p.set(p.get() + 1);
            std::task::Poll::<()>::Pending
        }));
        giong::yield_now().await;
        assert_eq!(polls.get(), 1);
        stale.borrow_mut().take().unwrap().wake();
        for _ in 0..4 {
            giong::yield_now().await;
        }
        assert_eq!(polls.get(), 1, "the stale waker polled another task");
        next.abort();
    });
}

/// A task that is aborted while it waits in the run queue is not polled
/// again, and the queue's entry for it does no harm when its turn comes:
/// the tasks spawned next, which take its slot (and its block's size), are
/// each polled as they should be.
#[test]
fn a_task_aborted_while_it_is_queued_leaves_a_stale_entry_that_is_skipped() {
    giong::block_on(async {
        for detach in [false, true] {
            let polls = Rc::new(Cell::new(0));
            let waker: Rc<RefCell<Option<std::task::Waker>>> = Rc::default();
            let (p, w) = (polls.clone(), waker.clone());
            let task = giong::spawn(std::future::poll_fn(move |cx| {
                p.set(p.get() + 1);
                *w.borrow_mut() = Some(cx.waker().clone());
                std::task::Poll::<()>::Pending
            }));
            giong::yield_now().await;
            assert_eq!(polls.get(), 1);
            // Queued, then aborted before its turn.
            waker.borrow().as_ref().unwrap().wake_by_ref();
            task.abort();
            assert!(task.is_finished());
            if detach {
                // The queue's entry is then all that holds the block
                // (besides the waker, dropped next).
                drop(task);
                waker.borrow_mut().take();
            }
            // Tasks of the same size, spawned while the stale entry waits.
            let others = Rc::new(Cell::new(0));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (o, w) = (others.clone(), waker.clone());
                    giong::spawn(std::future::poll_fn(move |_| {
                        o.set(o.get() + 1);
                        // Keeps the future the size of the aborted one.
                        let _ = &w;
                        std::task::Poll::Ready(())
                    }))
                })
                .collect();
            for _ in 0..4 {
                giong::yield_now().await;
            }
            assert_eq!(polls.get(), 1, "an aborted task was polled");
            assert_eq!(others.get(), 8);
            for h in handles {
                h.await.unwrap();
            }
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.tasks, 0, "{stats:?}");
        }
    });
}

/// A task that wakes itself in the poll it finishes in leaves an entry in
/// the run queue behind: its result is dropped when the task ends, not when
/// that entry's turn comes, and the entry is skipped.
#[test]
fn a_task_that_wakes_itself_and_finishes_is_not_polled_again() {
    let drops = Rc::new(Cell::new(0));
    giong::block_on({
        let drops = drops.clone();
        async move {
            let polls = Rc::new(Cell::new(0));
            for round in 0..20 {
                let (p, d) = (polls.clone(), drops.clone());
                let mut result = Some(Counted(d));
                let task = giong::spawn(std::future::poll_fn(move |cx| {
                    p.set(p.get() + 1);
                    cx.waker().wake_by_ref();
                    std::task::Poll::Ready(result.take().unwrap())
                }));
                if round % 2 == 0 {
                    // Detached: the task itself drops what it returned, in
                    // the batch it finishes in.
                    drop(task);
                    giong::yield_now().await;
                    assert_eq!(drops.get(), round + 1, "the result outlived its task");
                } else {
                    drop(task.await.unwrap());
                }
                assert_eq!(polls.get(), round + 1);
            }
            for _ in 0..4 {
                giong::yield_now().await;
            }
            assert_eq!(polls.get(), 20, "a finished task was polled again");
            assert_eq!(giong::observe::worker_stats().tasks, 0);
        }
    });
    assert_eq!(drops.get(), 20);
}

/// A task that aborts itself, through its own handle, after waking itself:
/// the abort takes effect when the poll returns, the future is dropped
/// once, and the wake-up left in the queue finds no task.
#[test]
fn a_task_that_wakes_and_aborts_itself_is_dropped_once_its_poll_returns() {
    let drops = Rc::new(Cell::new(0));
    giong::block_on({
        let drops = drops.clone();
        async move {
            let own: Rc<RefCell<Option<giong::JoinHandle<()>>>> = Rc::default();
            let polls = Rc::new(Cell::new(0));
            let (o, p) = (own.clone(), polls.clone());
            let guard = Counted(drops.clone());
            let task = giong::spawn(async move {
                let _guard = guard;
                std::future::poll_fn(|cx| {
                    p.set(p.get() + 1);
                    if let Some(own) = o.borrow().as_ref() {
                        cx.waker().wake_by_ref();
                        own.abort();
                        // Still running: the abort waits for this poll.
                        assert!(!own.is_finished());
                    }
                    cx.waker().wake_by_ref();
                    std::task::Poll::<()>::Pending
                })
                .await
            });
            giong::yield_now().await;
            assert_eq!(polls.get(), 1);
            *own.borrow_mut() = Some(task);
            giong::yield_now().await;
            assert_eq!(polls.get(), 2);
            assert_eq!(drops.get(), 1, "the aborted task's future was not dropped");
            let task = own.borrow_mut().take().unwrap();
            assert!(task.is_finished());
            assert!(task.await.unwrap_err().is_cancelled());
            for _ in 0..4 {
                giong::yield_now().await;
            }
            assert_eq!(polls.get(), 2, "an aborted task was polled");
        }
    });
    assert_eq!(drops.get(), 1);
}

/// Tasks that were woken and never polled again when the runtime ends:
/// the run queue's entries for them are let go of with the tasks, whoever
/// else still holds the block (a handle, a waker, nobody).
#[test]
fn a_runtime_that_ends_with_woken_tasks_in_its_run_queue_frees_them() {
    let drops = Rc::new(Cell::new(0));
    let (kept_handles, kept_wakers) = giong::block_on({
        let drops = drops.clone();
        async move {
            let wakers: Rc<RefCell<Vec<std::task::Waker>>> = Rc::default();
            let mut handles = Vec::new();
            for _ in 0..12 {
                let (w, guard) = (wakers.clone(), Counted(drops.clone()));
                handles.push(giong::spawn(async move {
                    let _guard = guard;
                    std::future::poll_fn(|cx| {
                        w.borrow_mut().push(cx.waker().clone());
                        std::task::Poll::<()>::Pending
                    })
                    .await
                }));
            }
            giong::yield_now().await;
            let wakers = std::mem::take(&mut *wakers.borrow_mut());
            assert_eq!(wakers.len(), 12);
            // Every task back in the run queue, and the runtime ends.
            for w in &wakers {
                w.wake_by_ref();
            }
            // A third with their handle kept, a third with a waker kept, a
            // third with neither.
            let kept_handles: Vec<_> = handles.drain(..4).collect();
            let kept_wakers: Vec<_> = wakers.into_iter().skip(4).take(4).collect();
            (kept_handles, kept_wakers)
        }
    });
    assert_eq!(drops.get(), 12, "the runtime left tasks behind");
    for w in &kept_wakers {
        w.wake_by_ref();
    }
    drop(kept_wakers);
    for h in &kept_handles {
        assert!(h.is_finished());
    }
    drop(kept_handles);
}

/// A task woken many times between two polls, from its own thread and
/// from others at once, is polled, sees every wake-up, and ends: the run
/// queue may hold several entries for it, each with its own count of the
/// block.
#[test]
fn a_task_woken_from_its_thread_and_from_others_at_once_sees_every_wake_up() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    giong::block_on(async {
        for _ in 0..if cfg!(miri) { 3 } else { 40 } {
            let events = Arc::new(AtomicUsize::new(0));
            let local: Rc<RefCell<Option<std::task::Waker>>> = Rc::default();
            let (tx, rx) = std::sync::mpsc::channel::<std::task::Waker>();
            let e = events.clone();
            let thread = std::thread::spawn(move || {
                let w = rx.recv().unwrap();
                for _ in 0..3 {
                    e.fetch_add(1, Ordering::SeqCst);
                    w.wake_by_ref();
                    std::thread::yield_now();
                }
            });
            let (e, l) = (events.clone(), local.clone());
            let mut sent = Some(tx);
            let task = giong::spawn(std::future::poll_fn(move |cx| {
                if let Some(tx) = sent.take() {
                    tx.send(cx.waker().clone()).unwrap();
                }
                *l.borrow_mut() = Some(cx.waker().clone());
                if e.load(Ordering::SeqCst) == 6 {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }));
            for _ in 0..3 {
                giong::yield_now().await;
                events.fetch_add(1, Ordering::SeqCst);
                if let Some(w) = local.borrow().as_ref() {
                    w.wake_by_ref();
                }
            }
            thread.join().unwrap();
            // The last wake-up may have come before the task stored the
            // waker this thread uses: wake it once more.
            giong::yield_now().await;
            if let Some(w) = local.borrow().as_ref() {
                w.wake_by_ref();
            }
            task.await.unwrap();
            local.borrow_mut().take();
        }
        assert_eq!(giong::observe::worker_stats().tasks, 0);
    });
}

/// A task woken from another thread while its waker's last clone is
/// dropped there: the block is given back by whichever side lets go last.
#[test]
fn wakers_dropped_on_other_threads_free_their_tasks() {
    giong::block_on(async {
        for round in 0..50 {
            let (tx, rx) = std::sync::mpsc::channel::<std::task::Waker>();
            let thread = std::thread::spawn(move || {
                let w = rx.recv().unwrap();
                w.wake();
            });
            let mut sent = Some(tx);
            let task = giong::spawn(std::future::poll_fn(move |cx| match sent.take() {
                Some(tx) => {
                    tx.send(cx.waker().clone()).unwrap();
                    std::task::Poll::Pending
                }
                None => std::task::Poll::Ready(round),
            }));
            assert_eq!(task.await.unwrap(), round);
            thread.join().unwrap();
        }
    });
}

/// Never finishes, and panics when dropped.
struct PendingPanicsWhenDropped;

impl std::future::Future for PendingPanicsWhenDropped {
    type Output = u32;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<u32> {
        std::task::Poll::Pending
    }
}

impl Drop for PendingPanicsWhenDropped {
    fn drop(&mut self) {
        panic!("drop panic (expected by this test)");
    }
}

#[test]
fn an_aborted_task_whose_future_panics_while_dropped_still_resolves_its_handle() {
    giong::block_on(async {
        let handle = giong::spawn(PendingPanicsWhenDropped);
        // Polled once, so that the abort drops a started future.
        giong::yield_now().await;
        handle.abort();
        assert!(handle.is_finished(), "the abort left the handle unfinished");
        let result = giong::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("the handle of the aborted task never resolved");
        assert!(
            matches!(&result, Err(e) if e.is_panic()),
            "{:?}",
            result.as_ref().map_err(|e| e.is_panic())
        );
    });
}

// ------------------------------------------------------------ Builder::lifo_slot

/// A task that waits until `ready` is set, keeping its waker in `waker`.
fn wait_for(
    ready: Rc<Cell<bool>>,
    waker: Rc<RefCell<Option<std::task::Waker>>>,
) -> impl Future<Output = ()> {
    std::future::poll_fn(move |cx| {
        if ready.get() {
            return std::task::Poll::Ready(());
        }
        *waker.borrow_mut() = Some(cx.waker().clone());
        std::task::Poll::Pending
    })
}

/// What the producer of [`hand_over_order`] does after it woke the consumer.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    /// Waits for the consumer's answer, then logs `p2`.
    Answer,
    /// Yields, then logs `p2`.
    Yield,
    /// Returns.
    Finish,
}

/// A consumer `c` waits; a producer `p` waits for the main future, then
/// wakes `c`, logs `p` and does what `then` says; `c` logs `c` and answers.
/// Three fillers yield until the main future starts `p`, then log `f` once:
/// the run queue holds the fillers when the main future wakes `p` (their
/// own wake-ups do not count for the slot, and the fan-out that spawned
/// them all is over by then).
fn hand_over_order(builder: giong::Builder, then: Then, profile: bool) -> Vec<&'static str> {
    builder
        .block_on(async move {
            if profile {
                giong::handle().set_profiling(true);
            }
            let log = Rc::new(RefCell::new(Vec::new()));
            let ready = Rc::new(Cell::new(false));
            let waker = Rc::new(RefCell::new(None::<std::task::Waker>));
            let answer = Rc::new(Cell::new(false));
            let answer_waker = Rc::new(RefCell::new(None::<std::task::Waker>));
            let start = Rc::new(Cell::new(false));
            let start_waker = Rc::new(RefCell::new(None::<std::task::Waker>));
            let mut handles = Vec::new();
            {
                let (log, ready, waker) = (log.clone(), ready.clone(), waker.clone());
                let (answer, answer_waker) = (answer.clone(), answer_waker.clone());
                handles.push(giong::spawn(async move {
                    wait_for(ready, waker).await;
                    log.borrow_mut().push("c");
                    answer.set(true);
                    if let Some(w) = answer_waker.borrow_mut().take() {
                        w.wake();
                    }
                }));
            }
            {
                let (log, ready, waker) = (log.clone(), ready.clone(), waker.clone());
                let (start, start_waker) = (start.clone(), start_waker.clone());
                handles.push(giong::spawn(async move {
                    wait_for(start, start_waker).await;
                    ready.set(true);
                    waker.borrow_mut().take().expect("c waits").wake();
                    log.borrow_mut().push("p");
                    match then {
                        Then::Answer => wait_for(answer, answer_waker).await,
                        Then::Yield => giong::yield_now().await,
                        Then::Finish => return,
                    }
                    log.borrow_mut().push("p2");
                }));
            }
            for _ in 0..3 {
                let (log, start) = (log.clone(), start.clone());
                handles.push(giong::spawn(async move {
                    while !start.get() {
                        giong::yield_now().await;
                    }
                    log.borrow_mut().push("f");
                }));
            }
            // `c` and `p` wait from here on, and the fillers yield.
            giong::yield_now().await;
            giong::yield_now().await;
            start.set(true);
            start_waker.borrow_mut().take().expect("p waits").wake();
            for h in handles {
                h.await.unwrap();
            }
            if profile {
                giong::handle().set_profiling(false);
            }
            let log = log.borrow().clone();
            log
        })
        .unwrap()
}

/// With the slot, the task a poll wakes (or spawns) is polled right after
/// that poll, ahead of the tasks queued before it; without, it waits for
/// its turn behind them. Here a request and its answer: `c`'s answer
/// finishes `c`, so `p` waits for its turn behind the fillers.
#[test]
fn lifo_slot_polls_a_woken_task_right_after_the_task_that_woke_it() {
    let fifo = hand_over_order(giong::Builder::new().lifo_slot(false), Then::Answer, false);
    assert_eq!(fifo, ["f", "f", "f", "p", "c", "p2"]);
    let lifo = hand_over_order(giong::Builder::new().lifo_slot(true), Then::Answer, false);
    assert_eq!(lifo, ["p", "c", "f", "f", "f", "p2"]);
}

/// A task that wakes another and then itself (`yield_now`) does not take
/// the slot: the task it woke does, and it goes to the back of the queue.
#[test]
fn lifo_slot_leaves_a_task_that_wakes_itself_at_the_back_of_the_queue() {
    let fifo = hand_over_order(giong::Builder::new().lifo_slot(false), Then::Yield, false);
    assert_eq!(fifo, ["f", "f", "f", "p", "c", "p2"]);
    let lifo = hand_over_order(giong::Builder::new().lifo_slot(true), Then::Yield, false);
    assert_eq!(lifo, ["p", "c", "f", "f", "f", "p2"]);
}

/// A task that wakes another in its last poll hands the slot to no one:
/// the task it woke waits for its turn.
#[test]
fn lifo_slot_is_not_handed_over_by_a_task_that_finished() {
    let lifo = hand_over_order(giong::Builder::new().lifo_slot(true), Then::Finish, false);
    assert_eq!(lifo, ["p", "f", "f", "f", "c"]);
}

/// A task that spawns eight others and then awaits each in turn is polled
/// as often with the slot as without (twice): each of them wakes it as it
/// finishes, which hands it no slot, so it finds them all done at once.
#[test]
fn lifo_slot_a_task_joining_many_is_not_polled_once_per_task() {
    fn joiner_polls(builder: giong::Builder) -> u32 {
        builder
            .block_on(async {
                let polls = Rc::new(Cell::new(0u32));
                let p = polls.clone();
                let mut join = Box::pin(async {
                    let handles: Vec<_> =
                        (0..8u64).map(|i| giong::spawn(async move { i })).collect();
                    let mut sum = 0;
                    for h in handles {
                        sum += h.await.unwrap();
                    }
                    sum
                });
                let joiner = giong::spawn(std::future::poll_fn(move |cx| {
                    p.set(p.get() + 1);
                    join.as_mut().poll(cx)
                }));
                assert_eq!(joiner.await.unwrap(), 28);
                polls.get()
            })
            .unwrap()
    }
    assert_eq!(joiner_polls(giong::Builder::new().lifo_slot(false)), 2);
    assert_eq!(joiner_polls(giong::Builder::new().lifo_slot(true)), 2);
}

/// Tasks spawned together (in one poll) start in the order they were
/// spawned with the slot too, and tasks that only yield keep that order:
/// none is polled twice in a row, since a task that wakes itself goes to the
/// back of the queue.
#[test]
fn lifo_slot_does_not_poll_a_yielding_task_twice_in_a_row() {
    fn log(builder: giong::Builder) -> Vec<usize> {
        builder
            .block_on(async {
                let log = Rc::new(RefCell::new(Vec::new()));
                let handles: Vec<_> = (0..4usize)
                    .map(|id| {
                        let log = log.clone();
                        giong::spawn(async move {
                            for _ in 0..5 {
                                log.borrow_mut().push(id);
                                giong::yield_now().await;
                            }
                        })
                    })
                    .collect();
                for h in handles {
                    h.await.unwrap();
                }
                let log = log.borrow().clone();
                log
            })
            .unwrap()
    }
    let fifo = log(giong::Builder::new().lifo_slot(false));
    assert!(fifo.chunks(4).all(|t| t == [0, 1, 2, 3]), "{fifo:?}");
    let lifo = log(giong::Builder::new().lifo_slot(true));
    assert!(lifo.chunks(4).all(|t| t == [0, 1, 2, 3]), "{lifo:?}");
}

/// Tasks woken or spawned together (a fan-out: here by one poll of the
/// main future) that each hand work to one gatherer and wake it: the
/// gatherer is polled once, after all of them, with the slot as without it,
/// and finds their work in one batch. Each producer's wake is the only one
/// its poll makes, but the gatherer waits until the last task of the
/// fan-out has been polled (a group commit, an HTTP/2 connection's writer).
#[test]
fn lifo_slot_tasks_woken_together_feed_their_gatherer_in_one_batch() {
    fn batches(builder: giong::Builder, spawned: bool) -> Vec<usize> {
        builder
            .block_on(async move {
                let work = Rc::new(RefCell::new(Vec::new()));
                let gatherer_waker = Rc::new(RefCell::new(None::<std::task::Waker>));
                let batches = Rc::new(RefCell::new(Vec::new()));
                let gatherer = {
                    let (work, gatherer_waker, batches) =
                        (work.clone(), gatherer_waker.clone(), batches.clone());
                    giong::spawn(std::future::poll_fn(move |cx| {
                        let got = work.borrow_mut().split_off(0).len();
                        if got > 0 {
                            batches.borrow_mut().push(got);
                        }
                        if batches.borrow().iter().sum::<usize>() == 4 {
                            return std::task::Poll::Ready(());
                        }
                        *gatherer_waker.borrow_mut() = Some(cx.waker().clone());
                        std::task::Poll::Pending
                    }))
                };
                let go = Rc::new(Cell::new(false));
                let go_wakers = Rc::new(RefCell::new(Vec::<std::task::Waker>::new()));
                let producer = |n: usize| {
                    let (work, gatherer_waker) = (work.clone(), gatherer_waker.clone());
                    let (go, go_wakers) = (go.clone(), go_wakers.clone());
                    async move {
                        if !spawned {
                            std::future::poll_fn(|cx| {
                                if go.get() {
                                    return std::task::Poll::Ready(());
                                }
                                go_wakers.borrow_mut().push(cx.waker().clone());
                                std::task::Poll::Pending
                            })
                            .await;
                        }
                        work.borrow_mut().push(n);
                        if let Some(w) = gatherer_waker.borrow_mut().take() {
                            w.wake();
                        }
                        // Not its last poll: a task that finishes hands the
                        // slot to no one anyway.
                        giong::yield_now().await;
                    }
                };
                // The gatherer waits from here on.
                giong::yield_now().await;
                let producers: Vec<_> = if spawned {
                    (0..4).map(|n| giong::spawn(producer(n))).collect()
                } else {
                    let producers: Vec<_> = (0..4).map(|n| giong::spawn(producer(n))).collect();
                    // The producers wait from here on; then one poll wakes
                    // them all.
                    giong::yield_now().await;
                    go.set(true);
                    for w in go_wakers.borrow_mut().drain(..) {
                        w.wake();
                    }
                    producers
                };
                for p in producers {
                    p.await.unwrap();
                }
                gatherer.await.unwrap();
                let batches = batches.borrow().clone();
                batches
            })
            .unwrap()
    }
    for spawned in [true, false] {
        assert_eq!(
            batches(giong::Builder::new().lifo_slot(false), spawned),
            [4]
        );
        assert_eq!(batches(giong::Builder::new().lifo_slot(true), spawned), [4]);
    }
}

/// A task spawned alone by a poll takes the slot, as a task woken alone
/// does: it runs right after the poll that spawned it, ahead of the tasks
/// already queued.
#[test]
fn lifo_slot_polls_a_task_spawned_alone_right_after_its_spawner() {
    fn order(builder: giong::Builder) -> Vec<&'static str> {
        builder
            .block_on(async {
                let log = Rc::new(RefCell::new(Vec::new()));
                let start = Rc::new(Cell::new(false));
                let fillers: Vec<_> = (0..3)
                    .map(|_| {
                        let (log, start) = (log.clone(), start.clone());
                        giong::spawn(async move {
                            while !start.get() {
                                giong::yield_now().await;
                            }
                            log.borrow_mut().push("f");
                        })
                    })
                    .collect();
                giong::yield_now().await;
                giong::yield_now().await;
                start.set(true);
                let child = {
                    let log = log.clone();
                    giong::spawn(async move { log.borrow_mut().push("s") })
                };
                child.await.unwrap();
                for f in fillers {
                    f.await.unwrap();
                }
                let log = log.borrow().clone();
                log
            })
            .unwrap()
    }
    assert_eq!(
        order(giong::Builder::new().lifo_slot(false)),
        ["f", "f", "f", "s"]
    );
    assert_eq!(
        order(giong::Builder::new().lifo_slot(true)),
        ["s", "f", "f", "f"]
    );
}

/// The slot with the turns of a worker with many tasks (prefetching) and
/// of `max_send_delay`: every task still runs once a round, and only the
/// task the main future woke last moves, to the front.
#[test]
fn many_tasks_woken_in_any_order_all_run_with_the_lifo_slot() {
    wake_many_tasks_in_a_shuffled_order(giong::Builder::new().lifo_slot(true), false);
    wake_many_tasks_in_a_shuffled_order(
        giong::Builder::new()
            .lifo_slot(true)
            .max_send_delay(std::time::Duration::from_millis(1)),
        false,
    );
}

/// Two tasks that wake each other forever do not starve the worker: with
/// the slot, the pair is polled at most four times (one entry from the run
/// queue, then three from the slot) between two polls of a third task that
/// keeps yielding, and a timer and a TCP round trip complete meanwhile.
#[test]
fn lifo_slot_ping_pong_does_not_starve_other_tasks_timers_or_io() {
    for lifo in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let echo = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).unwrap();
            stream.write_all(&buf).unwrap();
        });
        let (most, moves) = giong::Builder::new()
            .lifo_slot(lifo)
            .block_on(async move {
                let stop = Rc::new(Cell::new(false));
                // Whose turn it is (even: 0, odd: 1), and each side's waker.
                let turn = Rc::new(Cell::new(0u64));
                let wakers: Rc<RefCell<[Option<std::task::Waker>; 2]>> =
                    Rc::new(RefCell::new([None, None]));
                // Pair polls since the third task last ran, and the most seen.
                let since = Rc::new(Cell::new(0u32));
                let most = Rc::new(Cell::new(0u32));
                let mut pair = Vec::new();
                for side in 0..2u64 {
                    let (stop, turn, wakers, since) =
                        (stop.clone(), turn.clone(), wakers.clone(), since.clone());
                    pair.push(giong::spawn(std::future::poll_fn(move |cx| {
                        if stop.get() {
                            return std::task::Poll::Ready(());
                        }
                        since.set(since.get() + 1);
                        if turn.get() % 2 == side {
                            turn.set(turn.get() + 1);
                            let other = wakers.borrow_mut()[1 - side as usize].take();
                            if let Some(w) = other {
                                w.wake();
                            }
                        }
                        wakers.borrow_mut()[side as usize] = Some(cx.waker().clone());
                        std::task::Poll::Pending
                    })));
                }
                let third = {
                    let (stop, since, most) = (stop.clone(), since.clone(), most.clone());
                    giong::spawn(async move {
                        let mut polls = 0u64;
                        while !stop.get() {
                            // From its second poll on: both of the pair
                            // were runnable before the first.
                            let pair_polls = since.replace(0);
                            if polls > 0 {
                                most.set(most.get().max(pair_polls));
                            }
                            polls += 1;
                            giong::yield_now().await;
                        }
                        polls
                    })
                };
                let timer = giong::spawn(async {
                    giong::time::sleep(Duration::from_millis(20)).await;
                });
                let io = giong::spawn(async move {
                    let stream = giong::net::TcpStream::connect(addr).await.unwrap();
                    stream.write_all(b"ping".to_vec()).await.0.unwrap();
                    let mut got = Vec::new();
                    while got.len() < 4 {
                        let data = stream.recv().await.unwrap();
                        assert!(!data.is_empty(), "closed early");
                        got.extend_from_slice(&data);
                    }
                    got
                });
                let both = async {
                    timer.await.unwrap();
                    io.await.unwrap()
                };
                let got = giong::time::timeout(Duration::from_secs(30), both)
                    .await
                    .expect("the timer or the I/O starved");
                assert_eq!(got, b"ping");
                stop.set(true);
                // Let the pair see `stop`.
                for w in wakers.borrow_mut().iter_mut() {
                    if let Some(w) = w.take() {
                        w.wake();
                    }
                }
                for p in pair {
                    p.await.unwrap();
                }
                let third_polls = third.await.unwrap();
                assert!(third_polls > 1, "the third task starved");
                (most.get(), turn.get())
            })
            .unwrap();
        echo.join().unwrap();
        assert!(moves > 4, "lifo {lifo}: the pair made {moves} moves");
        if lifo {
            // One entry from the run queue, then three from the slot.
            assert_eq!(most, 4, "pair polls between two polls of the third task");
        } else {
            assert!(
                most <= 2,
                "{most} pair polls between two polls of the third task"
            );
        }
    }
}

/// A task woken into the slot and aborted by the task that woke it, in the
/// same poll, is not polled and resolves as cancelled; a task spawned into
/// its table slot meanwhile runs once to completion.
#[test]
fn lifo_slot_a_woken_task_aborted_by_its_waker_is_not_polled() {
    giong::Builder::new()
        .lifo_slot(true)
        .block_on(async {
            let polled = Rc::new(Cell::new(0u32));
            let ready = Rc::new(Cell::new(false));
            let waker = Rc::new(RefCell::new(None::<std::task::Waker>));
            let victim = {
                let (polled, ready, waker) = (polled.clone(), ready.clone(), waker.clone());
                giong::spawn(async move {
                    polled.set(polled.get() + 1);
                    wait_for(ready, waker).await;
                    polled.set(polled.get() + 100);
                })
            };
            giong::yield_now().await;
            assert_eq!(polled.get(), 1);
            let ran = Rc::new(Cell::new(0u32));
            let (late, handle) = {
                let ran = ran.clone();
                let waker = waker.clone();
                giong::spawn(async move {
                    ready.set(true);
                    waker.borrow_mut().take().unwrap().wake();
                    victim.abort();
                    // Takes the aborted task's slot in the table.
                    let late = giong::spawn(async move {
                        ran.set(ran.get() + 1);
                    });
                    (late, victim)
                })
                .await
                .unwrap()
            };
            late.await.unwrap();
            assert_eq!(ran.get(), 1);
            assert!(handle.await.unwrap_err().is_cancelled());
            assert_eq!(polled.get(), 1, "the aborted task was polled again");
        })
        .unwrap();
}

/// The main future's last poll wakes a task: the runtime still ends, and
/// drops that task's future once.
#[test]
fn lifo_slot_a_task_woken_by_the_main_futures_last_poll_is_dropped_once() {
    struct Dropped(Rc<Cell<u32>>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = Rc::new(Cell::new(0u32));
    let d = drops.clone();
    giong::Builder::new()
        .lifo_slot(true)
        .block_on(async move {
            let ready = Rc::new(Cell::new(false));
            let waker = Rc::new(RefCell::new(None::<std::task::Waker>));
            {
                let (ready, waker) = (ready.clone(), waker.clone());
                giong::spawn(async move {
                    let _guard = Dropped(d);
                    wait_for(ready, waker).await;
                    std::future::pending::<()>().await;
                });
            }
            giong::yield_now().await;
            // Woken by the main future's last poll: polled once more from
            // the slot, it waits for good, and the runtime ends.
            ready.set(true);
            waker.borrow_mut().take().unwrap().wake();
        })
        .unwrap();
    assert_eq!(drops.get(), 1);
}

/// With `short_polls_first` the slot is ignored: the woken task does not
/// run ahead of the tasks that were queued before it.
///
/// Not one order. `short_polls_first` ranks a task by how long its polls
/// measured, and a filler whose poll the thread spent preempted is ranked
/// long and left for the end of the turn: `["f", "f", "p", "f", "c", "p2"]`
/// under ThreadSanitizer, where a quiet machine gives `["f", "f", "f", "p",
/// "c", "p2"]`. With two or three fillers ranked long, `c` even runs before
/// the last of them (a short task woken meanwhile goes before the next long
/// one). What holds however the polls measure is that a filler runs before
/// `c`: a pass polls no task woken during it, the fillers are ahead of `p`
/// among the short tasks and among the long ones, and after `p` a long
/// filler is polled before the tasks woken meanwhile. With the slot `c` runs
/// right after `p`, ahead of every filler.
#[cfg(target_os = "linux")]
#[test]
fn lifo_slot_is_ignored_with_short_polls_first() {
    fn at(order: &[&str], name: &str) -> usize {
        order.iter().position(|&task| task == name).unwrap()
    }
    // The property tells the two apart: it does not hold with the slot.
    let slot = hand_over_order(giong::Builder::new().lifo_slot(true), Then::Answer, false);
    assert!(at(&slot, "c") < at(&slot, "f"), "{slot:?}");

    let order = hand_over_order(
        giong::Builder::new()
            .lifo_slot(true)
            .short_polls_first(true),
        Then::Answer,
        false,
    );
    let mut tasks = order.clone();
    tasks.sort_unstable();
    assert_eq!(tasks, ["c", "f", "f", "f", "p", "p2"], "{order:?}");
    assert!(at(&order, "f") < at(&order, "c"), "{order:?}");
    assert!(at(&order, "p") < at(&order, "c"), "{order:?}");
    assert!(at(&order, "c") < at(&order, "p2"), "{order:?}");
}

/// With profiling on (the timed copy of the batch) the slot works as
/// without it.
#[test]
fn lifo_slot_works_while_profiling() {
    let order = hand_over_order(giong::Builder::new().lifo_slot(true), Then::Yield, true);
    assert_eq!(order, ["p", "c", "f", "f", "f", "p2"]);
}
