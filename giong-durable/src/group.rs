//! Group commit per worker tick.
//!
//! Every `append` made by the tasks of one worker during one turn of its
//! executor joins the same batch. The journal's flusher task, woken by the
//! first append of a batch, yields once (so the other ready tasks get to
//! append too), then hands the whole batch to the backend in one commit (one
//! fsync) and wakes every task waiting on it. While a commit is in flight,
//! new appends gather in the next batch.
//!
//! # Whose work a commit is
//!
//! A batch carries the records of many workflows, so its commit must not run
//! as the work of one of them. [`giong::spawn`] gives a task the budget and
//! the capability grant of the task that calls it: were the flusher started
//! by whichever append comes first, one tenant's full budget would hold up
//! every workflow's records, and a file or a connection that the backend
//! opens could be refused by a grant that has nothing to do with it. So the
//! flusher is started where the journal is opened, runs in the context of
//! that place, and stays until the journal is dropped or closed.
//!
//! Without it (the journal was opened outside a runtime, or the runtime it
//! was opened in has ended) an append starts a flusher that ends with its
//! work. That one too is under the grants the journal was opened under, which
//! the journal keeps; the budget is out of reach then, and it runs outside
//! any.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::pin;
use std::rc::{Rc, Weak};
use std::task::{Poll, Waker};

use crate::Error;

/// Where a batch goes.
pub(crate) trait Backend: 'static {
    /// What a batch holds: journal entries, or for the file journal any of
    /// its records.
    type Item: 'static;

    /// Makes every item durable, in one commit, and says for each whether
    /// it was written (`false`: the journal already held an entry at its
    /// place, which is left as it was, or the workflow is another worker's).
    fn commit(&self, batch: &[Self::Item]) -> impl Future<Output = Result<Vec<bool>, Error>>;

    /// The error for an item that was not written.
    fn refused(item: &Self::Item) -> Error;

    /// Runs after each batch, when its appends have their results; the next
    /// batch waits for it.
    fn tidy(&self) -> impl Future<Output = ()> {
        async {}
    }
}

/// Where an append waits for its batch.
#[derive(Default)]
struct Slot {
    result: Option<Result<(), Error>>,
    waker: Option<Waker>,
}

/// The appends waiting for one batch, in the order of its items. Each gets a
/// result: the ones that have none when this is dropped (the flusher was
/// dropped with its runtime) get an error, so that no append waits for ever.
#[derive(Default)]
struct Slots(Vec<Rc<RefCell<Slot>>>);

impl Slots {
    fn settle(&mut self, mut result: impl FnMut(usize) -> Result<(), Error>) {
        for (i, slot) in self.0.drain(..).enumerate() {
            let waker = {
                let mut s = slot.borrow_mut();
                s.result = Some(result(i));
                s.waker.take()
            };
            if let Some(w) = waker {
                crate::wake(w);
            }
        }
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        self.settle(|_| {
            Err(Error::journal(
                "the runtime ended while the record was being written",
            ))
        });
    }
}

struct State<T> {
    pending: Vec<T>,
    slots: Slots,
}

/// What a journal and its flusher task share.
#[derive(Default)]
struct Flusher {
    /// The task lives: an append need not start one.
    running: Cell<bool>,
    /// The task, while it has nothing to do.
    waker: Cell<Option<Waker>>,
    /// It ends when it has nothing to do.
    closed: Cell<bool>,
}

impl Flusher {
    fn wake(&self) {
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

pub(crate) struct GroupCommit<B: Backend> {
    backend: B,
    /// Those the journal was opened under.
    grants: giong::companion::MadeUnder,
    state: RefCell<State<B::Item>>,
    flusher: Rc<Flusher>,
    /// A batch is being committed.
    committing: Cell<bool>,
    /// A batch was committed.
    done: giong::sync::Notify,
}

impl<B: Backend> Drop for GroupCommit<B> {
    fn drop(&mut self) {
        // It finds the journal gone, and ends.
        self.flusher.wake();
    }
}

impl<B: Backend> GroupCommit<B> {
    /// Commits to `backend` in the context of the caller (see the
    /// [module's documentation](self)).
    pub(crate) fn new(backend: B) -> Rc<Self> {
        let gc = Rc::new(GroupCommit {
            backend,
            grants: giong::companion::MadeUnder::new(),
            state: RefCell::new(State {
                pending: Vec::new(),
                slots: Slots::default(),
            }),
            flusher: Rc::default(),
            committing: Cell::new(false),
            done: giong::sync::Notify::new(),
        });
        if giong::try_worker_id().is_some() {
            gc.start_flusher(true);
        }
        gc
    }

    pub(crate) fn backend(&self) -> &B {
        &self.backend
    }

    /// Adds `entry` to the current batch, at once; what is returned waits
    /// until it is durable, and holds nothing of it meanwhile.
    pub(crate) fn append(
        self: &Rc<Self>,
        entry: B::Item,
    ) -> impl Future<Output = Result<(), Error>> + use<B> {
        let slot = Rc::new(RefCell::new(Slot::default()));
        {
            let mut st = self.state.borrow_mut();
            st.pending.push(entry);
            st.slots.0.push(slot.clone());
        }
        if self.flusher.running.get() {
            self.flusher.wake();
        } else {
            self.start_flusher(false);
        }
        poll_fn(move |cx| {
            let mut s = slot.borrow_mut();
            match s.result.take() {
                Some(r) => Poll::Ready(r),
                None => {
                    s.waker = Some(giong::companion::kept_waker(cx.waker()));
                    Poll::Pending
                }
            }
        })
    }

    /// Starts the flusher task, which `stays` when it has nothing to do or
    /// ends with its work.
    fn start_flusher(self: &Rc<Self>, stays: bool) {
        self.flusher.running.set(true);
        let this = Running {
            gc: Rc::downgrade(self),
            flusher: self.flusher.clone(),
        };
        let flush = self.grants.run(flush(this, stays));
        if stays {
            giong::spawn(flush);
        } else {
            // Started by an append, whose budget is not the journal's.
            giong::budget::outside(|| giong::spawn(flush));
        }
    }

    /// Waits until what was appended so far is committed, or failed, and
    /// ends the flusher task: it would hold up the end of a runtime that
    /// waits for its tasks.
    pub(crate) async fn close(&self) {
        self.flusher.closed.set(true);
        self.flusher.wake();
        // It ends when nothing is left to commit. It holds the journal while
        // it looks for more: whoever drops the journal next has let its file
        // go.
        loop {
            let done = self.done.notified();
            if !self.flusher.running.get() {
                return;
            }
            done.await;
        }
    }

    /// Waits until what was appended so far is committed, or failed.
    #[cfg(any(test, feature = "postgres"))]
    pub(crate) async fn idle(&self) {
        loop {
            let done = self.done.notified();
            if !self.has_work() && !self.committing.get() {
                return;
            }
            done.await;
        }
    }

    fn has_work(&self) -> bool {
        !self.state.borrow().pending.is_empty()
    }

    /// Commits what has gathered, in one batch.
    async fn commit(&self) {
        let (batch, mut slots) = {
            let mut st = self.state.borrow_mut();
            // The next batch is mostly as large as this one.
            let next = st.pending.len().min(64);
            let batch = std::mem::replace(&mut st.pending, Vec::with_capacity(next));
            let slots = std::mem::replace(&mut st.slots, Slots(Vec::with_capacity(next)));
            (batch, slots)
        };
        self.committing.set(true);
        let result = {
            let mut commit = pin!(self.backend.commit(&batch));
            poll_fn(|cx| {
                // A panic fails this batch and not the ones after it. The
                // future that panicked is not polled again.
                catch_unwind(AssertUnwindSafe(|| commit.as_mut().poll(cx))).unwrap_or_else(
                    |payload| {
                        let failed = panicked(&*payload);
                        crate::drop_quietly(payload);
                        Poll::Ready(Err(failed))
                    },
                )
            })
            .await
        };
        slots.settle(|i| match &result {
            Ok(written) if written.get(i) == Some(&true) => Ok(()),
            Ok(_) => Err(B::refused(&batch[i])),
            Err(e) => Err(e.clone()),
        });
        drop(batch);
        let mut tidy = pin!(self.backend.tidy());
        poll_fn(|cx| {
            // Nor does a panic here end the flusher.
            catch_unwind(AssertUnwindSafe(|| tidy.as_mut().poll(cx))).unwrap_or_else(|payload| {
                crate::drop_quietly(payload);
                Poll::Ready(())
            })
        })
        .await;
        self.committing.set(false);
        self.done.notify_waiters();
    }
}

/// The error for a batch whose commit panicked.
fn panicked(payload: &(dyn std::any::Any + Send)) -> Error {
    let why = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    Error::journal(format!("the journal's writer panicked: {why}"))
}

/// Held by the flusher task: when the task ends, or is dropped with its
/// runtime, the next append starts another.
struct Running<B: Backend> {
    gc: Weak<GroupCommit<B>>,
    flusher: Rc<Flusher>,
}

impl<B: Backend> Drop for Running<B> {
    fn drop(&mut self) {
        self.flusher.running.set(false);
        // Only a task that was dropped leaves anything: it is not written
        // later, when the workflows it is of may have been recovered.
        if let Some(gc) = self.gc.upgrade() {
            let mut st = gc.state.borrow_mut();
            let (pending, slots) = (
                std::mem::take(&mut st.pending),
                std::mem::take(&mut st.slots),
            );
            drop(st);
            drop((pending, slots));
            gc.committing.set(false);
            gc.done.notify_waiters();
        }
    }
}

/// The flusher task.
async fn flush<B: Backend>(this: Running<B>, stays: bool) {
    loop {
        // The journal, once it has something to commit; nothing when it is
        // time to end.
        let work = poll_fn(|cx| {
            let Some(gc) = this.gc.upgrade() else {
                return Poll::Ready(None);
            };
            if gc.has_work() {
                return Poll::Ready(Some(gc));
            }
            if !stays || this.flusher.closed.get() {
                return Poll::Ready(None);
            }
            this.flusher.waker.set(Some(cx.waker().clone()));
            Poll::Pending
        });
        let Some(gc) = work.await else {
            return;
        };
        loop {
            // Let every other task that is ready this turn append first:
            // before a batch, and after it the tasks it woke.
            giong::yield_now().await;
            if !gc.has_work() {
                break;
            }
            gc.commit().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Code;
    use std::cell::Cell;
    use std::time::Duration;

    /// Writes numbers; what each commit does next is up to the test.
    #[derive(Default)]
    struct Numbers {
        written: RefCell<Vec<u32>>,
        next: Cell<Next>,
    }

    #[derive(Clone, Copy, Default)]
    enum Next {
        #[default]
        Write,
        /// All but the last, of which it says nothing.
        Lose,
        Panic,
        PanicAfter,
        Hang,
    }

    impl Backend for Numbers {
        type Item = u32;

        async fn commit(&self, batch: &[u32]) -> Result<Vec<bool>, Error> {
            giong::yield_now().await;
            let mut kept = batch.len();
            match self.next.take() {
                Next::Write => {}
                Next::Lose => kept -= 1,
                Next::Panic => panic!("the disk is on fire"),
                Next::PanicAfter => self.next.set(Next::PanicAfter),
                Next::Hang => std::future::pending().await,
            }
            self.written.borrow_mut().extend(&batch[..kept]);
            Ok(vec![true; kept])
        }

        fn refused(n: &u32) -> Error {
            Error::journal(format!("{n} was refused"))
        }

        async fn tidy(&self) {
            if let Next::PanicAfter = self.next.get() {
                self.next.set(Next::Write);
                panic!("nothing is tidy")
            }
        }
    }

    /// Lets the flusher go to sleep, which has nothing to do.
    async fn asleep(gc: &Rc<GroupCommit<Numbers>>) {
        while gc.flusher.waker.replace(None).map(Waker::wake).is_none() {
            giong::yield_now().await;
        }
        giong::yield_now().await;
        giong::yield_now().await;
    }

    /// `append`, with a limit that only a hang reaches.
    async fn append(gc: &Rc<GroupCommit<Numbers>>, n: u32) -> Result<(), Error> {
        giong::time::timeout(Duration::from_secs(30), gc.append(n))
            .await
            .expect("an append hangs")
    }

    #[test]
    fn a_commit_that_panics_fails_its_batch_and_no_other() {
        giong::block_on(async {
            let gc = GroupCommit::new(Numbers::default());
            append(&gc, 1).await.unwrap();
            gc.backend().next.set(Next::Panic);
            // Both in one batch.
            let (mut two, mut three) = (pin!(append(&gc, 2)), pin!(append(&gc, 3)));
            poll_fn(|cx| {
                assert!(two.as_mut().poll(cx).is_pending());
                assert!(three.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            for e in [two.await.unwrap_err(), three.await.unwrap_err()] {
                assert_eq!(e.code(), Code::DurableJournal);
                assert!(e.message().contains("the disk is on fire"), "{e}");
            }
            append(&gc, 4).await.unwrap();
            assert_eq!(*gc.backend().written.borrow(), [1, 4]);
            // Nor does one after the commit do harm.
            gc.backend().next.set(Next::PanicAfter);
            append(&gc, 5).await.unwrap();
            append(&gc, 6).await.unwrap();
            assert_eq!(*gc.backend().written.borrow(), [1, 4, 5, 6]);
        });
    }

    #[test]
    fn what_a_commit_says_nothing_of_was_not_written() {
        giong::block_on(async {
            let gc = GroupCommit::new(Numbers::default());
            gc.backend().next.set(Next::Lose);
            let e = append(&gc, 1).await.unwrap_err();
            assert!(e.message().contains("1 was refused"), "{e}");
        });
    }

    /// A waker that an application wrote may panic. The other appends of its
    /// batch were given no result, and waited for good.
    #[test]
    fn a_waker_that_panics_holds_up_no_other_append() {
        struct Panics;
        impl std::task::Wake for Panics {
            fn wake(self: std::sync::Arc<Self>) {
                panic!("this waker panics");
            }
        }
        giong::block_on(async {
            let gc = GroupCommit::new(Numbers::default());
            append(&gc, 1).await.unwrap();
            let waker = Waker::from(std::sync::Arc::new(Panics));
            let mut cx = std::task::Context::from_waker(&waker);
            let mut broken = Box::pin(gc.append(2));
            assert!(broken.as_mut().poll(&mut cx).is_pending());
            let next = giong::time::timeout(Duration::from_secs(20), gc.append(3)).await;
            next.expect("nobody told it").unwrap();
            // What it was to tell of is there.
            broken.await.unwrap();
            assert_eq!(*gc.backend().written.borrow(), [1, 2, 3]);
        });
    }

    #[test]
    fn idle_waits_for_what_was_appended() {
        giong::block_on(async {
            let gc = GroupCommit::new(Numbers::default());
            gc.idle().await;
            for n in 1..=2 {
                let gc = gc.clone();
                giong::spawn(async move { append(&gc, n).await.unwrap() });
                giong::yield_now().await;
            }
            gc.idle().await;
            assert_eq!(*gc.backend().written.borrow(), [1, 2]);
        });
    }

    #[test]
    fn a_journal_goes_on_after_the_runtime_it_was_opened_in_ended() {
        let (gc, second, third) = giong::block_on(async {
            let gc = GroupCommit::new(Numbers::default());
            append(&gc, 1).await.unwrap();
            // The runtime ends in the middle of a commit, with another
            // append gathered behind it.
            gc.backend().next.set(Next::Hang);
            #[allow(clippy::async_yields_async)] // It hands over the wait.
            let appending = async |n| {
                let gc = gc.clone();
                let mut append = Box::pin(async move { append(&gc, n).await });
                poll_fn(|cx| {
                    assert!(append.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                append
            };
            let second = appending(2).await;
            // Until it hangs, not only until it began.
            while !matches!(gc.backend().next.get(), Next::Write) {
                giong::yield_now().await;
            }
            assert!(gc.committing.get());
            let third = appending(3).await;
            (gc.clone(), second, third)
        });
        giong::block_on(async {
            // Whoever waits outlived the runtime, and hears of it.
            for left in [second, third] {
                let e = left.await.unwrap_err();
                assert!(e.message().contains("the runtime ended"), "{e}");
            }
            gc.idle().await;
            append(&gc, 4).await.unwrap();
            assert_eq!(*gc.backend().written.borrow(), [1, 4]);
        });
    }

    #[test]
    fn a_flusher_that_sleeps_ends_with_the_journal_or_when_it_is_closed() {
        giong::block_on(async {
            let tasks = || giong::observe::worker_stats().tasks;
            let before = tasks();
            let gc = GroupCommit::new(Numbers::default());
            asleep(&gc).await;
            drop(gc);
            let soon = Duration::from_secs(30);
            let ended = async || {
                let left = async {
                    while tasks() > before {
                        giong::yield_now().await;
                    }
                };
                let left = giong::time::timeout(soon, left).await;
                left.expect("a task is left");
            };
            ended().await;
            let gc = GroupCommit::new(Numbers::default());
            asleep(&gc).await;
            let closed = giong::time::timeout(soon, gc.close());
            closed.await.expect("it sleeps on");
            ended().await;
        });
    }

    #[test]
    fn the_flusher_ends_with_the_journal_or_when_it_is_closed() {
        giong::block_on(async {
            let tasks = || giong::observe::worker_stats().tasks;
            let before = tasks();
            let gc = GroupCommit::new(Numbers::default());
            append(&gc, 1).await.unwrap();
            assert_eq!(tasks(), before + 1);
            drop(gc);
            while tasks() > before {
                giong::yield_now().await;
            }
        });
        // Closed, the idle flusher ends though the journal is there, and
        // what is appended after that still gets written.
        giong::block_on(async {
            let tasks = || giong::observe::worker_stats().tasks;
            let before = tasks();
            let gc = GroupCommit::new(Numbers::default());
            let last = giong::spawn({
                let gc = gc.clone();
                async move { append(&gc, 1).await }
            });
            giong::yield_now().await;
            gc.close().await;
            last.await.unwrap().unwrap();
            for n in 2..5 {
                while tasks() > before {
                    giong::yield_now().await;
                }
                append(&gc, n).await.unwrap();
            }
            assert_eq!(*gc.backend().written.borrow(), [1, 2, 3, 4]);
        });
    }

    /// The task that writes is started where the journal is opened, so that a
    /// full budget of whoever appends first holds up no other's records.
    #[test]
    fn a_commit_is_not_charged_to_the_task_that_appends() {
        use giong::budget::{Budget, Limits};

        giong::block_on(async {
            let gc = GroupCommit::new(Numbers::default());
            let tenant = Budget::new("tenant", Limits::new());
            let theirs = gc.clone();
            let task = tenant.spawn(async move { append(&theirs, 1).await }).await;
            task.await.unwrap().unwrap();
            assert_eq!(
                tenant.stats().tasks.peak,
                1,
                "the tenant pays for the writer"
            );
        });
    }

    #[test]
    fn a_journal_opened_outside_a_runtime_works_in_one() {
        let gc = GroupCommit::new(Numbers::default());
        for n in 0..3 {
            giong::block_on(async {
                let tasks = || giong::observe::worker_stats().tasks;
                let before = tasks();
                append(&gc, n).await.unwrap();
                // The flusher ends with its work: nobody will close it.
                let ended = async {
                    while tasks() > before {
                        giong::yield_now().await;
                    }
                };
                let ended = giong::time::timeout(Duration::from_secs(30), ended);
                ended.await.expect("a task is left");
            });
        }
        assert_eq!(*gc.backend().written.borrow(), [0, 1, 2]);
    }
}
