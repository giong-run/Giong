//! News of workflows, for the tasks of this process that wait for it: a
//! message was stored for a workflow, or it finished.
//!
//! A task that waits takes a [`News`] of its workflow, then looks in its
//! journal, and looks again each time there is news. Only news of that
//! workflow reaches it: what the other workflows do costs it nothing.
//!
//! # No news is lost
//!
//! A waiting task does, in this order:
//!
//! 1. register ([`News::of`]: under the lock of the workflow's shard),
//! 2. forget the news told so far ([`News::clear`]: under the lock of its
//!    own seat),
//! 3. look in the journal; if it finds nothing,
//! 4. sleep until the seat has news ([`News::next`]), then go on from 2.
//!
//! Whoever changes something (stores the message, records the finish) makes
//! the change visible in the journal first, and only then calls [`tell`],
//! which takes the shard's lock and marks every seat it finds there. Let one
//! change concern the workflow a task waits for:
//!
//! * If `tell` took the shard's lock before the task registered, then the
//!   change came before the look (the lock orders the change, `tell`, the
//!   registration and the look, in that order, across threads): the look
//!   finds it.
//! * Otherwise `tell` finds the seat and marks it. If the task clears the
//!   mark in step 2, the clearing came after the marking (the seat's lock
//!   orders them), so the look after it comes after the change, and finds
//!   it. If the task does not clear it in step 2, the mark is there when
//!   step 4 reads it, or is made while the task sleeps, and `tell` then
//!   takes the waker the task left under the same lock: the task looks
//!   again.
//!
//! In every case a look begins after the change, whichever threads the two
//! run on. `tests/postgres.rs` checks it across workers with a poll
//! interval that no test can wait for.
//!
//! # Cost
//!
//! A wait registers once, however often it looks. Registering, leaving and
//! telling each take one of [`SHARDS`] locks and a search in that shard's
//! map: they do not depend on how many other tasks wait, but for the depth
//! of that map (the logarithm of their number divided by [`SHARDS`]). A
//! task that sleeps costs nothing until its news comes.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

/// A hash of the workflow's key (`Engine::news_id`): two workflows that share one
/// only wake each other for nothing.
pub(crate) type WorkflowId = u64;

/// How many locks the waiting tasks are spread over, so that workers seldom
/// meet at one. A power of two.
const SHARDS: usize = 64;

/// The tasks waiting for news of the workflows of one shard, by workflow and
/// then by the number of the registration.
type Seats = BTreeMap<(WorkflowId, u64), Arc<Seat>>;

/// One shard, on cache lines of its own.
#[repr(align(128))]
struct Shard(Mutex<Seats>);

static WAITING: [Shard; SHARDS] = [const { Shard(Mutex::new(BTreeMap::new())) }; SHARDS];

/// Numbers the registrations.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Where one waiting task is told its news.
struct Seat {
    told: Mutex<Told>,
    /// The thread that the task waits on (see [`hears_all`]).
    #[cfg(test)]
    thread: std::thread::ThreadId,
}

#[derive(Default)]
struct Told {
    /// There was news since the task last cleared this.
    news: bool,
    /// The task, while it sleeps.
    waker: Option<Waker>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing here panics while it holds a lock, and each change is whole.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The shard of `workflow`. Ids often follow each other or are multiples of
/// something: the multiplication (by 2^64 over the golden ratio) spreads
/// both over the shards.
fn shard(workflow: WorkflowId) -> &'static Mutex<Seats> {
    let h = workflow.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    &WAITING[(h >> (64 - SHARDS.trailing_zeros())) as usize].0
}

/// Whether `seat` hears what is told to all waiting tasks.
#[cfg(not(test))]
fn hears_all(_: &Seat) -> bool {
    true
}

/// In the tests of this crate only what its own thread tells: each test has
/// its engines on one, and the end of an engine would wake what waits in
/// another test, where news that got lost would then not be missed.
#[cfg(test)]
fn hears_all(seat: &Seat) -> bool {
    seat.thread == std::thread::current().id()
}

/// Tells the tasks of this process, on any worker, that wait for news of
/// `workflow` (all of them for `None`) to look in their journals again.
///
/// Call it once the change is visible in the journal, not before.
pub(crate) fn tell(workflow: Option<WorkflowId>) {
    // The wakers are called once the lock is released: waking may take
    // other locks, and wake a task that comes back here.
    let mark = |seat: &Arc<Seat>| {
        let mut told = lock(&seat.told);
        told.news = true;
        told.waker.take()
    };
    match workflow {
        Some(id) => {
            let wakers: Vec<Waker> = lock(shard(id))
                .range((id, 0)..=(id, u64::MAX))
                .filter_map(|(_, seat)| mark(seat))
                .collect();
            wakers.into_iter().for_each(crate::wake);
        }
        None => {
            for shard in &WAITING {
                let wakers: Vec<Waker> = lock(&shard.0)
                    .values()
                    .filter(|seat| hears_all(seat))
                    .filter_map(mark)
                    .collect();
                wakers.into_iter().for_each(crate::wake);
            }
        }
    }
}

/// A place among the tasks waiting for news of one workflow, from [`of`]
/// until it is dropped.
///
/// [`of`]: Self::of
pub(crate) struct News {
    key: (WorkflowId, u64),
    seat: Arc<Seat>,
}

impl News {
    /// Registers for news of `workflow`, before looking in the journal.
    pub(crate) fn of(workflow: WorkflowId) -> News {
        let key = (workflow, NEXT.fetch_add(1, Ordering::Relaxed));
        let seat = Arc::new(Seat {
            told: Mutex::default(),
            #[cfg(test)]
            thread: std::thread::current().id(),
        });
        lock(shard(workflow)).insert(key, seat.clone());
        News { key, seat }
    }

    /// Forgets the news told so far: the look that follows sees all of it.
    pub(crate) fn clear(&self) {
        lock(&self.seat.told).news = false;
    }

    /// Waits for news told since the last [`clear`](Self::clear).
    ///
    /// Cancel safe: news told meanwhile is kept for the next call.
    pub(crate) async fn next(&self) {
        poll_fn(|cx| self.poll(cx)).await
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut told = lock(&self.seat.told);
        if told.news {
            return Poll::Ready(());
        }
        let old = match &told.waker {
            Some(w) if giong::companion::wakes_same(w, cx.waker()) => None,
            _ => told.waker.replace(giong::companion::kept_waker(cx.waker())),
        };
        // A waker's drop may run anything: not under the lock.
        drop(told);
        drop(old);
        Poll::Pending
    }
}

impl Drop for News {
    fn drop(&mut self) {
        let seat = lock(shard(self.key.0)).remove(&self.key);
        debug_assert!(seat.is_some(), "registered until dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll(news: &News, count: &Arc<Count>) -> Poll<()> {
        let waker = Waker::from(count.clone());
        use std::future::Future;
        pin!(news.next()).poll(&mut Context::from_waker(&waker))
    }

    // Workflow ids no other test of this binary waits for.
    const A: WorkflowId = u64::MAX - 1;
    const B: WorkflowId = u64::MAX - 2;

    #[test]
    fn news_reaches_the_tasks_waiting_for_its_workflow_and_no_other() {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let (one, two, other) = (News::of(A), News::of(A), News::of(B));
        for n in [&one, &two, &other] {
            assert_eq!(poll(n, &count), Poll::Pending);
        }
        tell(Some(A));
        assert_eq!(count.0.load(Ordering::SeqCst), 2);
        assert_eq!(poll(&one, &count), Poll::Ready(()));
        assert_eq!(poll(&two, &count), Poll::Ready(()));
        assert_eq!(poll(&other, &count), Poll::Pending);
        // Told while nobody sleeps: kept until it is cleared.
        one.clear();
        assert_eq!(poll(&one, &count), Poll::Pending);
        tell(None);
        assert_eq!(poll(&one, &count), Poll::Ready(()));
        assert_eq!(poll(&other, &count), Poll::Ready(()));
    }

    /// A wait may move to another task, or be polled by another waker.
    #[test]
    fn the_waker_that_polled_last_is_woken() {
        let [first, last] = [(); 2].map(|()| Arc::new(Count(AtomicUsize::new(0))));
        let id = u64::MAX - 4;
        let news = News::of(id);
        assert_eq!(poll(&news, &first), Poll::Pending);
        assert_eq!(poll(&news, &last), Poll::Pending);
        tell(Some(id));
        let woken = [first, last].map(|count| count.0.load(Ordering::SeqCst));
        assert_eq!(woken, [0, 1]);
    }

    #[test]
    fn a_dropped_registration_leaves_nothing_behind() {
        let id = u64::MAX - 3;
        drop(News::of(id));
        let kept = News::of(id);
        assert_eq!(lock(shard(id)).range((id, 0)..=(id, u64::MAX)).count(), 1);
        drop(kept);
        assert_eq!(lock(shard(id)).range((id, 0)..=(id, u64::MAX)).count(), 0);
    }

    #[test]
    fn neighbouring_workflows_are_spread_over_the_shards() {
        for step in [1u64, 64, 1 << 20, 1 << 32] {
            let mut used = std::collections::HashSet::new();
            for i in 0..1_000u64 {
                used.insert(shard(i.wrapping_mul(step)) as *const _ as usize);
            }
            assert!(
                used.len() > SHARDS / 2,
                "step {step}: {} shards",
                used.len()
            );
        }
    }
}
