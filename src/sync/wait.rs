//! The queue of waiting tasks that [`Semaphore`](super::Semaphore) (and so
//! [`Mutex`](super::Mutex) and [`RwLock`](super::RwLock)),
//! [`Notify`](super::Notify) and [`broadcast`](super::broadcast) share.
//!
//! A waiting future holds its own [`Waiter`] node, and the queue links the
//! nodes into a FIFO list: waiting allocates nothing. The list belongs to
//! the lock of the primitive that holds it (a [`Mutex`](super::shim::Mutex)
//! around it, or around a struct that holds it), and every link is read and
//! written only with that lock held. A node is pinned inside its future, so
//! its address is stable while it is linked; the future's `Drop` unlinks it
//! under the same lock before the memory goes.
//!
//! What a waiting future reads without the lock is the node's
//! [`Waiter::state`], which the side that wakes it sets last, with
//! `Release`, after it has unlinked the node and taken its waker: from the
//! moment the future can see it, nobody touches the node again.

use std::marker::PhantomPinned;
use std::ptr::NonNull;
use std::task::Waker;

use super::shim::{AtomicUsize, Cell, Ordering};

/// The node is waiting, or not yet queued.
pub(crate) const WAITING: usize = 0;
/// The node was given what it waited for (permits, a notification).
pub(crate) const DONE: usize = 1;
/// The node was woken because the primitive closed (a semaphore closed,
/// every sender of a channel gone).
pub(crate) const CLOSED: usize = 2;
/// A [`Notify`](super::Notify) node woken by `notify_waiters` rather than
/// `notify_one`: a future dropped before it sees the wake-up does not pass
/// it on.
pub(crate) const DONE_ALL: usize = 3;

/// The part of a node only the holder of the list's lock touches.
pub(crate) struct Links {
    prev: Option<NonNull<Waiter>>,
    next: Option<NonNull<Waiter>>,
    /// `true` while the node is in the list.
    linked: bool,
    pub(crate) waker: Option<Waker>,
    /// What the node waits for: permits for a semaphore, the generation of
    /// `notify_waiters` it was queued in for a `Notify`, the position of the
    /// next value for a broadcast channel (its low bits, on 32 bits).
    pub(crate) tag: usize,
}

/// One waiting future's node.
pub(crate) struct Waiter {
    pub(crate) state: AtomicUsize,
    links: Cell<Links>,
    _pinned: PhantomPinned,
}

// SAFETY: the links are touched only with the owning list's lock held (each
// method that reaches them says so), and the state is atomic.
unsafe impl Send for Waiter {}
// SAFETY: as above.
unsafe impl Sync for Waiter {}

impl Waiter {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicUsize::new(WAITING),
            links: Cell::new(Links {
                prev: None,
                next: None,
                linked: false,
                waker: None,
                tag: 0,
            }),
            _pinned: PhantomPinned,
        }
    }

    /// The node's links.
    ///
    /// # Safety
    ///
    /// The caller holds the lock of the list the node is in (or is queued
    /// into), and no other reference to the links is alive.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn links(&self) -> &mut Links {
        // SAFETY: the lock gives the caller the only access (its promise).
        self.links.with_mut(|l| unsafe { &mut *l })
    }

    /// Tells the wait guard that this node was queued on the semaphore at
    /// `sem`, by a wait its lock has just labelled if `labelled`. Its future
    /// calls `waits::left` before it goes.
    #[cold]
    pub(crate) fn watch(&self, sem: *const (), labelled: bool, waker: &Waker) {
        if let Some(state) = super::shim::plain(&self.state) {
            // SAFETY: the node is pinned in its future, which calls `left`
            // when it is served or dropped; a leaked one keeps its memory.
            // Whenever it is polled it borrows the lock that the label names.
            unsafe {
                crate::observe::waits::queued(
                    (self as *const Self).cast(),
                    state,
                    sem,
                    labelled,
                    waker,
                )
            };
        }
    }

    /// Stores `waker` in the node, cloning it only when it changed. Returns
    /// the one it replaces, which another task polled the future with, to be
    /// dropped after the lock is released: dropping the last waker of a task
    /// may run arbitrary code.
    ///
    /// # Safety
    ///
    /// As for [`links`](Self::links).
    #[must_use]
    pub(crate) unsafe fn set_waker(&self, waker: &Waker) -> Option<Waker> {
        // SAFETY: the caller's promise.
        let links = unsafe { self.links() };
        match &links.waker {
            Some(w) if w.will_wake(waker) => None,
            _ => links.waker.replace(waker.clone()),
        }
    }
}

/// A FIFO list of [`Waiter`] nodes. Every method needs the lock that guards
/// the list, which `&mut self` stands for: the list lives inside a mutex.
pub(crate) struct List {
    head: Option<NonNull<Waiter>>,
    tail: Option<NonNull<Waiter>>,
}

// SAFETY: the list holds pointers to nodes whose links it only touches
// through `&mut self`, that is with its lock held; the nodes are `Sync`.
unsafe impl Send for List {}

impl List {
    pub(crate) const fn new() -> Self {
        Self {
            head: None,
            tail: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// The first node, if any.
    pub(crate) fn front(&self) -> Option<NonNull<Waiter>> {
        self.head
    }

    /// Links `node` at the back.
    ///
    /// # Safety
    ///
    /// `node` is not in any list, is pinned, and stays alive until it is
    /// unlinked (by [`pop_front`](Self::pop_front) or
    /// [`remove`](Self::remove)) under this list's lock.
    pub(crate) unsafe fn push_back(&mut self, node: NonNull<Waiter>) {
        // SAFETY: the lock (`&mut self`) and the caller's promise give us
        // the node's links, and the tail's.
        unsafe {
            let links = node.as_ref().links();
            debug_assert!(!links.linked);
            links.prev = self.tail;
            links.next = None;
            links.linked = true;
            match self.tail {
                Some(tail) => tail.as_ref().links().next = Some(node),
                None => self.head = Some(node),
            }
        }
        self.tail = Some(node);
    }

    /// Unlinks and returns the first node.
    pub(crate) fn pop_front(&mut self) -> Option<NonNull<Waiter>> {
        let node = self.head?;
        // SAFETY: a node in the list is alive (`push_back`'s promise), and
        // the lock gives us its links.
        unsafe { self.unlink(node) };
        Some(node)
    }

    /// Unlinks `node` if it is in this list. Returns whether it was.
    ///
    /// # Safety
    ///
    /// `node` is alive and, if linked, linked in this list.
    pub(crate) unsafe fn remove(&mut self, node: NonNull<Waiter>) -> bool {
        // SAFETY: the caller's promise and the lock.
        unsafe {
            if !node.as_ref().links().linked {
                return false;
            }
            self.unlink(node);
        }
        true
    }

    /// # Safety
    ///
    /// `node` is linked in this list.
    unsafe fn unlink(&mut self, node: NonNull<Waiter>) {
        // SAFETY: linked nodes are alive and the lock is held.
        unsafe {
            let links = node.as_ref().links();
            let (prev, next) = (links.prev.take(), links.next.take());
            links.linked = false;
            match prev {
                Some(p) => p.as_ref().links().next = next,
                None => self.head = next,
            }
            match next {
                Some(n) => n.as_ref().links().prev = prev,
                None => self.tail = prev,
            }
        }
    }
}

/// Wakers collected under a lock, to be woken after it is released: a
/// waker may run arbitrary code, and waking a giong task on another worker
/// touches that worker's queue, which should not wait on this lock.
pub(crate) struct WakeList {
    wakers: [Option<Waker>; WakeList::CAPACITY],
    len: usize,
}

impl WakeList {
    const CAPACITY: usize = 32;

    pub(crate) fn new() -> Self {
        Self {
            wakers: Default::default(),
            len: 0,
        }
    }

    /// Whether another waker fits. When it does not, release the lock, call
    /// [`wake_all`](Self::wake_all), and take the lock again.
    pub(crate) fn has_room(&self) -> bool {
        self.len < Self::CAPACITY
    }

    pub(crate) fn push(&mut self, waker: Option<Waker>) {
        debug_assert!(self.has_room());
        if let Some(waker) = waker {
            self.wakers[self.len] = Some(waker);
            self.len += 1;
        }
    }

    pub(crate) fn wake_all(&mut self) {
        for slot in &mut self.wakers[..self.len] {
            if let Some(waker) = slot.take() {
                waker.wake();
            }
        }
        self.len = 0;
    }
}

impl Drop for WakeList {
    fn drop(&mut self) {
        self.wake_all();
    }
}

/// Unlinks `node`'s waker and marks it `state` (`DONE`, `CLOSED` or
/// `DONE_ALL`), handing its waker to `wakers`. The node must not be touched
/// after this: its future may see the state and go.
///
/// # Safety
///
/// `node` was just unlinked from a list whose lock the caller holds, and is
/// alive.
pub(crate) unsafe fn finish(node: NonNull<Waiter>, state: usize, wakers: &mut WakeList) {
    // SAFETY: the caller's promise: alive, and its links are ours.
    unsafe {
        let node = node.as_ref();
        wakers.push(node.links().waker.take());
        node.state.store(state, Ordering::Release);
    }
}
