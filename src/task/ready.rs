//! Which members of a scope or task group were woken, so that only those
//! are polled. Wakers may be called from any thread, hence the lock; every
//! member is polled on the worker that owns the scope or group.

use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{RawWaker, RawWakerVTable, Waker};

use crate::companion::{kept_waker, wakes_same};
use crate::runtime::lock;

#[derive(Default)]
pub(crate) struct Ready {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    woken: Vec<usize>,
    /// The task that polls the scope or group.
    parent: Option<Waker>,
}

impl Ready {
    /// Records the waker of the task that polls the members.
    pub(crate) fn set_parent(&self, waker: &Waker) {
        let mut inner = lock(&self.inner);
        let old = match &inner.parent {
            Some(w) if wakes_same(w, waker) => return,
            _ => inner.parent.replace(kept_waker(waker)),
        };
        // Outside the lock: the last waker of a task may take what the task
        // owned with it, and that may wake a member.
        drop(inner);
        drop(old);
    }

    /// Marks member `id` as woken, and wakes the parent.
    pub(crate) fn push(&self, id: usize) {
        let parent = {
            let mut inner = lock(&self.inner);
            inner.woken.push(id);
            inner.parent.clone()
        };
        if let Some(parent) = parent {
            crate::executor::wake(parent);
        }
    }

    /// Wakes the parent without marking a member.
    pub(crate) fn wake_parent(&self) {
        let parent = lock(&self.inner).parent.clone();
        if let Some(parent) = parent {
            crate::executor::wake(parent);
        }
    }

    /// Takes the members woken so far into `out` (which it clears first).
    pub(crate) fn take(&self, out: &mut Vec<usize>) {
        out.clear();
        mem::swap(&mut lock(&self.inner).woken, out);
    }

    pub(crate) fn clear(&self) {
        lock(&self.inner).woken.clear();
    }
}

/// The waker of one member.
pub(crate) struct MemberWaker {
    id: usize,
    ready: Arc<Ready>,
    /// Set while the member's id is in `ready`, so each wake records it once.
    queued: AtomicBool,
}

impl MemberWaker {
    /// A waker for member `id`, already marked woken (it has to be polled
    /// a first time).
    pub(crate) fn new(id: usize, ready: &Arc<Ready>) -> (Arc<MemberWaker>, Waker) {
        let state = Arc::new(MemberWaker {
            id,
            ready: ready.clone(),
            queued: AtomicBool::new(true),
        });
        ready.push(id);
        let waker = state.clone().into_waker();
        (state, waker)
    }

    /// A waker for member `id`, not marked woken: for a member polled
    /// right away.
    pub(crate) fn idle(id: usize, ready: &Arc<Ready>) -> (Arc<MemberWaker>, Waker) {
        let state = Arc::new(MemberWaker {
            id,
            ready: ready.clone(),
            queued: AtomicBool::new(false),
        });
        let waker = state.clone().into_waker();
        (state, waker)
    }

    fn into_waker(self: Arc<Self>) -> Waker {
        // SAFETY: the pointer owns a count of an `Arc<MemberWaker>`, which
        // is `Send` and `Sync`, and `MEMBER_WAKER` treats it as such.
        unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(self).cast(), &MEMBER_WAKER)) }
    }

    /// Called right before the member is polled.
    ///
    /// A swap, not a store: a waker on another thread that still sees `true`
    /// leaves without queueing the member and relies on this poll to see
    /// what it published, which only reading its `true` guarantees. With a
    /// store, about 100 in a million such wake-ups of a scope's body were
    /// lost on x86 (`tests/wake.rs`). The same rule as for a task's own flag:
    /// see `RunFlag::begin_poll` in `src/notify.rs`, and its loom model.
    pub(crate) fn clear(&self) {
        self.queued.swap(false, Ordering::AcqRel);
    }
}

/// The waker of a member: its pointer owns a count of an `Arc<MemberWaker>`.
/// Written out rather than made by `Waker::from`, so that it has one
/// address, by which `giong::grant` knows a waker of giong's own.
pub(crate) static MEMBER_WAKER: RawWakerVTable = RawWakerVTable::new(
    |p| {
        // SAFETY: the pointer is of an `Arc<MemberWaker>` this waker holds a
        // count of (as in the three below).
        unsafe { Arc::increment_strong_count(p.cast::<MemberWaker>()) };
        RawWaker::new(p, &MEMBER_WAKER)
    },
    // SAFETY: as above; `wake` gives the count back.
    |p| unsafe { Arc::from_raw(p.cast::<MemberWaker>()) }.wake(),
    // SAFETY: as above; the waker keeps its count.
    |p| unsafe { &*p.cast::<MemberWaker>() }.wake(),
    // SAFETY: as above; the waker's count, given back once.
    |p| drop(unsafe { Arc::from_raw(p.cast::<MemberWaker>()) }),
);

impl MemberWaker {
    fn wake(&self) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            self.ready.push(self.id);
        }
    }
}
