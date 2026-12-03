//! Group commit per worker tick.
//!
//! Every `append` made by the tasks of one worker during one turn of its
//! executor joins the same batch. A flusher task, spawned on the first append
//! of a batch, yields once (so the other ready tasks get to append too), then
//! hands the whole batch to the backend in one commit (one fsync) and wakes
//! every task waiting on it. While a commit is in flight, new appends gather
//! in the next batch.

use std::cell::RefCell;
use std::future::{poll_fn, Future};
use std::rc::Rc;
use std::task::{Poll, Waker};

use crate::Error;

/// Where a batch goes.
pub(crate) trait Backend: 'static {
    /// What a batch holds: journal entries, or for the file journal any of
    /// its records.
    type Item: 'static;

    /// Makes every item durable, in one commit, and says for each whether
    /// it was written (`false`: the journal already held an entry at its
    /// place, which is left as it was).
    fn commit(&self, batch: &[Self::Item]) -> impl Future<Output = Result<Vec<bool>, Error>>;

    /// The error for an item that was not written.
    fn refused(item: &Self::Item) -> Error;
}

/// Counters, for the benchmarks.
#[derive(Clone, Copy, Debug, Default)]
pub struct GroupStats {
    /// Commits made.
    pub commits: u64,
    /// Entries committed.
    pub entries: u64,
    /// The most entries one commit carried.
    pub max_batch: u64,
}

#[derive(Default)]
struct Slot {
    result: Option<Result<(), Error>>,
    waker: Option<Waker>,
}

struct State<T> {
    pending: Vec<T>,
    slots: Vec<Rc<RefCell<Slot>>>,
    flushing: bool,
    stats: GroupStats,
}

pub(crate) struct GroupCommit<B: Backend> {
    backend: B,
    state: RefCell<State<B::Item>>,
}

impl<B: Backend> GroupCommit<B> {
    pub(crate) fn new(backend: B) -> Rc<Self> {
        Rc::new(GroupCommit {
            backend,
            state: RefCell::new(State {
                pending: Vec::new(),
                slots: Vec::new(),
                flushing: false,
                stats: GroupStats::default(),
            }),
        })
    }

    pub(crate) fn backend(&self) -> &B {
        &self.backend
    }

    pub(crate) fn stats(&self) -> GroupStats {
        self.state.borrow().stats
    }

    /// Adds `entry` to the current batch and waits until it is durable.
    pub(crate) async fn append(self: &Rc<Self>, entry: B::Item) -> Result<(), Error> {
        let slot = Rc::new(RefCell::new(Slot::default()));
        {
            let mut st = self.state.borrow_mut();
            st.pending.push(entry);
            st.slots.push(slot.clone());
            if !st.flushing {
                st.flushing = true;
                giong::spawn(flush(self.clone()));
            }
        }
        poll_fn(|cx| {
            let mut s = slot.borrow_mut();
            match s.result.take() {
                Some(r) => Poll::Ready(r),
                None => {
                    s.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

async fn flush<B: Backend>(gc: Rc<GroupCommit<B>>) {
    loop {
        // Let every other task that is ready this turn append first.
        giong::yield_now().await;
        let (batch, slots) = {
            let mut st = gc.state.borrow_mut();
            if st.pending.is_empty() {
                st.flushing = false;
                return;
            }
            let batch = std::mem::take(&mut st.pending);
            let slots = std::mem::take(&mut st.slots);
            st.stats.commits += 1;
            st.stats.entries += batch.len() as u64;
            st.stats.max_batch = st.stats.max_batch.max(batch.len() as u64);
            (batch, slots)
        };
        let result = gc.backend.commit(&batch).await;
        for (i, slot) in slots.into_iter().enumerate() {
            let mut s = slot.borrow_mut();
            s.result = Some(match &result {
                Ok(written) if written.get(i) == Some(&true) => Ok(()),
                Ok(_) => Err(B::refused(&batch[i])),
                Err(e) => Err(e.clone()),
            });
            if let Some(w) = s.waker.take() {
                w.wake();
            }
        }
    }
}
