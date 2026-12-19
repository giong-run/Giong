//! Spawned tasks' memory, in blocks the worker reuses.
//!
//! Each spawn takes one block, which holds the state its wakers share with
//! the executor ([`Head`]), the task's future and the slot its result goes
//! to; the block is free again once the executor, the
//! [`JoinHandle`](crate::JoinHandle), every waker and every entry of the
//! worker's run queue have let go of it. The run queue holds pointers to
//! blocks: waking a task and polling it touch the block and nothing else.
//! Tasks often come
//! in bursts: a turn of the event loop can spawn and finish dozens, far more
//! than the allocator's own per-thread cache keeps (seven blocks of each
//! size in glibc), and its slow path then cost more than a quarter of a
//! spawn. So a block goes back to a cache of this thread's instead, bounded
//! in bytes, as giong-http does for handler futures: a spawn in a burst of
//! 64 takes 27% fewer instructions (`bench/spawn-burst.sh`, results in
//! `bench/results/task-blocks/`).
//!
//! `sync::oneshot` takes its channels' blocks from the same cache
//! ([`take_shared`] and [`give_known`]): a chain of a thousand tasks, each
//! answering the next through a oneshot, holds a thousand of them at once,
//! and the allocator's slow path was a quarter of each step
//! (`bench/core.sh chain`, results in `bench/results/core/vm-2026-12-07/`).
//!
//! [`TaskBox`] is the reference-counted pointer that owns a block: an `Rc`
//! whose wakers play the part of weak references (they keep the block, not
//! the value), whose memory comes from [`take`] and goes back through
//! [`give`], or [`give_known`] when the last waker goes on another thread.
//! (`Rc` cannot take its memory from anywhere but the global allocator on
//! stable Rust, `Rc::new_in` included.)

use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::mem;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::notify::RunFlag;
use crate::observe::Location;
use crate::runtime::WorkerShared;

/// Most bytes of free blocks kept for each block size. A task larger than
/// this is not kept at all: such tasks do not come in bursts.
const KEEP_BYTES: usize = 256 * 1024;
/// Most bytes of free blocks kept in all, whatever their sizes: a program
/// that spawns many kinds of task keeps no more than this per thread.
const KEEP_TOTAL: usize = 512 * 1024;

/// Free blocks of one size.
struct Blocks {
    layout: Layout,
    /// How many free blocks of this size are kept at most.
    keep: usize,
    free: Vec<NonNull<u8>>,
}

/// The free blocks of this thread, by size. A program has one entry per
/// kind of task it spawns, so a short list is searched.
struct Cache {
    sizes: Vec<Blocks>,
    /// Bytes of all the free blocks in `sizes`.
    bytes: usize,
}

impl Drop for Cache {
    fn drop(&mut self) {
        for blocks in &self.sizes {
            for &block in &blocks.free {
                // SAFETY: allocated in `allocate` with exactly this layout.
                unsafe { dealloc(block.as_ptr(), blocks.layout) };
            }
        }
    }
}

thread_local! {
    static CACHE: UnsafeCell<Cache> = const {
        UnsafeCell::new(Cache { sizes: Vec::new(), bytes: 0 })
    };
}

/// Runs `f` on this thread's cache, unless the thread is being torn down
/// and it is gone. An `UnsafeCell` rather than a `RefCell`: this runs twice
/// for every spawn.
#[inline(always)]
fn with_cache<R>(f: impl FnOnce(&mut Cache) -> R) -> Option<R> {
    CACHE
        .try_with(|cache| {
            // SAFETY: the cache belongs to this thread, and the only callers
            // (`take`, `give` and `give_slowly`) neither keep the reference
            // past `f` nor reach this function again from inside it: what
            // `f` calls is `Vec`'s own code and the global allocator, which
            // cannot get to this module's private functions. So no other
            // reference to the cache exists while `f` runs.
            f(unsafe { &mut *cache.get() })
        })
        .ok()
}

/// A block for `layout` (whose size is not zero).
///
/// Out of line, as is [`give`]: inlined, they made every `spawn` too large
/// for the compiler to inline it into its caller, and the future was then
/// built on the stack and copied (+46 instructions for a single spawn).
#[inline(never)]
pub(crate) fn take(layout: Layout) -> NonNull<u8> {
    let reused = with_cache(|cache| {
        let block = cache
            .sizes
            .iter_mut()
            .find(|b| b.layout == layout)
            .and_then(|b| b.free.pop());
        if block.is_some() {
            cache.bytes -= layout.size();
        }
        block
    })
    .flatten();
    match reused {
        Some(block) => block,
        None => allocate(layout),
    }
}

/// [`take`] for a block that may be given back on another thread (see
/// [`give_known`]): on a miss, this thread's cache learns the size, so that
/// the block comes back here when it is freed on this thread.
#[inline(never)]
pub(crate) fn take_shared(layout: Layout) -> NonNull<u8> {
    let reused = with_cache(
        |cache| match cache.sizes.iter_mut().find(|b| b.layout == layout) {
            Some(b) => {
                let block = b.free.pop();
                if block.is_some() {
                    cache.bytes -= layout.size();
                }
                block
            }
            None => {
                learn(cache, layout);
                None
            }
        },
    )
    .flatten();
    match reused {
        Some(block) => block,
        None => allocate(layout),
    }
}

/// Adds an empty list for `layout` to the cache, if blocks of its size are
/// kept at all.
#[cold]
#[inline(never)]
fn learn(cache: &mut Cache, layout: Layout) {
    if layout.size() <= KEEP_BYTES {
        cache.sizes.push(Blocks {
            layout,
            keep: KEEP_BYTES / layout.size(),
            free: Vec::new(),
        });
    }
}

/// [`give`] for a block from [`take_shared`], on whatever thread frees it:
/// kept only by a thread whose cache knows the size (one that takes such
/// blocks), and given to the allocator anywhere else. So a thread that only
/// frees blocks others took, such as a plain thread answering through a
/// oneshot, never fills a cache it does not use.
#[inline(never)]
pub(crate) fn give_known(block: NonNull<u8>, layout: Layout) {
    let kept = with_cache(|cache| {
        if cache.bytes + layout.size() > KEEP_TOTAL {
            return false;
        }
        match cache.sizes.iter_mut().find(|b| b.layout == layout) {
            Some(b) if b.free.len() < b.free.capacity() && b.free.len() < b.keep => {
                b.free.push(block);
                cache.bytes += layout.size();
                true
            }
            Some(_) => grow_and_keep(cache, block, layout),
            None => false,
        }
    })
    .unwrap_or(false);
    if !kept {
        // SAFETY: allocated in `allocate` with exactly this layout.
        unsafe { dealloc(block.as_ptr(), layout) };
    }
}

/// [`give_known`] for a size whose list is full to its capacity: grows it
/// as `give_slowly` does, up to `keep`.
#[cold]
#[inline(never)]
fn grow_and_keep(cache: &mut Cache, block: NonNull<u8>, layout: Layout) -> bool {
    let Some(blocks) = cache.sizes.iter_mut().find(|b| b.layout == layout) else {
        return false;
    };
    let len = blocks.free.len();
    if len >= blocks.keep {
        return false;
    }
    if len == blocks.free.capacity() {
        blocks.free.reserve_exact(len.max(4).min(blocks.keep - len));
    }
    blocks.free.push(block);
    cache.bytes += layout.size();
    true
}

/// A new block for `layout`, from the allocator.
#[cold]
#[inline(never)]
fn allocate(layout: Layout) -> NonNull<u8> {
    // SAFETY: the size is not zero (checked by the caller of `take`).
    NonNull::new(unsafe { alloc(layout) }).unwrap_or_else(|| handle_alloc_error(layout))
}

/// Gives a block from [`take`] back.
///
/// Kept apart from the rest: the usual case, a block for a size already
/// seen whose list has room, calls nothing.
#[inline(never)]
pub(crate) fn give(block: NonNull<u8>, layout: Layout) {
    let kept = with_cache(|cache| {
        if cache.bytes + layout.size() > KEEP_TOTAL {
            return false;
        }
        match cache.sizes.iter_mut().find(|b| b.layout == layout) {
            // Room without growing, and under `keep` (`reserve_exact` may
            // give more capacity than asked for).
            Some(b) if b.free.len() < b.free.capacity() && b.free.len() < b.keep => {
                b.free.push(block);
                cache.bytes += layout.size();
                true
            }
            _ => false,
        }
    })
    .unwrap_or(false);
    if !kept {
        give_slowly(block, layout);
    }
}

/// [`give`] for a size not seen yet, a list that has to grow or is full, or
/// a cache that holds [`KEEP_TOTAL`] bytes already.
#[cold]
#[inline(never)]
fn give_slowly(block: NonNull<u8>, layout: Layout) {
    let kept = with_cache(|cache| {
        if cache.bytes + layout.size() > KEEP_TOTAL || layout.size() > KEEP_BYTES {
            return false;
        }
        let index = match cache.sizes.iter().position(|b| b.layout == layout) {
            Some(index) => index,
            None => {
                cache.sizes.push(Blocks {
                    layout,
                    keep: KEEP_BYTES / layout.size(),
                    free: Vec::new(),
                });
                cache.sizes.len() - 1
            }
        };
        let blocks = &mut cache.sizes[index];
        let len = blocks.free.len();
        if len < blocks.keep {
            if len == blocks.free.capacity() {
                // Room for as many again, up to `keep`: `give` pushes
                // only while there is room.
                blocks.free.reserve_exact(len.max(4).min(blocks.keep - len));
            }
            blocks.free.push(block);
            cache.bytes += layout.size();
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if !kept {
        // SAFETY: allocated in `allocate` with exactly this layout.
        unsafe { dealloc(block.as_ptr(), layout) };
    }
}

/// Gives this thread's free blocks back to the allocator (see
/// `runtime::release_free_memory`): a burst of tasks has ended.
pub(crate) fn release() {
    with_cache(|cache| {
        for blocks in &mut cache.sizes {
            for block in blocks.free.drain(..) {
                // SAFETY: allocated in `allocate` with exactly this layout.
                unsafe { dealloc(block.as_ptr(), blocks.layout) };
            }
            blocks.free = Vec::new();
        }
        cache.bytes = 0;
    });
}

/// What the executor needs from a spawned task, whatever its future.
pub(crate) trait Runnable {
    /// Polls the future, catching its panics, until its result is delivered.
    fn run(&self, cx: &mut Context<'_>) -> Poll<()>;
    /// Drops the future if it has not finished, and tells the handle so.
    fn cancel(&self);
}

/// What the executor and the last waker call on a block they know only by
/// its [`Head`]: one per type of task, as a trait object's table is, but
/// reached from the block itself, so that a run-queue entry is one pointer.
pub(crate) struct Vtable {
    /// Polls the task in the block ([`Runnable::run`]).
    poll: unsafe fn(NonNull<Head>, &mut Context<'_>) -> Poll<()>,
    /// Gives the block back, with the layout it was taken with, from the
    /// thread that lets go of it last.
    free: unsafe fn(NonNull<Head>),
}

/// The tables of the blocks that hold a `T`.
struct Tables<T>(PhantomData<T>);

impl<T> Tables<T> {
    /// A block that the executor never polls (the tests' boxes).
    #[cfg(test)]
    const PLAIN: Vtable = Vtable {
        poll: never_polled,
        free: free_block::<T>,
    };
}

impl<T: Runnable> Tables<T> {
    const TASK: Vtable = Vtable {
        poll: poll_block::<T>,
        free: free_block::<T>,
    };
}

/// [`Vtable::poll`] for a block made as a `Block<T>`.
unsafe fn poll_block<T: Runnable>(head: NonNull<Head>, cx: &mut Context<'_>) -> Poll<()> {
    // SAFETY: the caller's promise ([`Head::poll`]): the head of a
    // `Block<T>` whose value is alive, reached through a pointer to the
    // whole block. Only the value is borrowed, and shared.
    let task = unsafe { &*ptr::addr_of!((*head.cast::<Block<T>>().as_ptr()).value) };
    task.run(cx)
}

#[cfg(test)]
unsafe fn never_polled(_: NonNull<Head>, _: &mut Context<'_>) -> Poll<()> {
    unreachable!("a block that is not a task was polled")
}

/// One reference of the owning thread in [`Head::refs`] (the executor's,
/// the handle's), and the bits that count them.
const OWNER: u32 = 1;
const OWNERS: u32 = 0xff;
/// One run-queue entry in [`Head::refs`]: the bits above [`OWNERS`].
const ENTRY: u32 = 0x100;

/// [`Head::state`]: the task is being polled.
const POLLING: u8 = 1;
/// [`Head::state`]: an abort was asked for while the task was being polled;
/// the executor lets go of the task when the poll returns.
const ABORT: u8 = 2;
/// [`Head::state`]: the executor has let go of the task (it finished or was
/// aborted): a run-queue entry left for it is stale.
const DONE: u8 = 4;

/// The start of every task's block: what the executor and the task's
/// wakers share, in the block's first cache line, ahead of the task itself.
///
/// A waker of a spawned task points here, as Tokio's task header does, and
/// so does each entry of the worker's run queue: a wake-up and the poll
/// after it touch the block alone, not a waker state in an allocation of its
/// own nor a slot of the worker's task table besides (a cache miss more
/// per poll each with thousands of tasks; `bench/results/run-queue/`).
///
/// Two counts keep the block alive. `refs` counts what the owning thread
/// holds, without atomics: its references (the executor's and the
/// [`JoinHandle`](crate::JoinHandle)'s), as `Rc` does, and the run-queue
/// entries that point here. When the references reach zero the value is
/// dropped here, on the thread that owns it (a task and its result need
/// not be `Send`), whatever entries are left: an entry keeps the block, not
/// the value. `wakers` counts the wakers, which any thread may hold, plus
/// one for all of `refs` together: whoever takes it to zero, here or on
/// another thread, gives the block back, which by then holds no value.
///
/// What a wake-up touches (`shared`, `queued`, `refs`) is the first sixteen
/// bytes: in one cache line wherever an allocator that aligns to sixteen
/// bytes put the block (with `shared` after `wakers` and `id`, a wake-up
/// took a second line for almost half of the blocks of `bench/prefetch`).
#[repr(C)]
pub(crate) struct Head {
    /// What the owning thread holds: its references in the low byte
    /// ([`OWNERS`]), one [`ENTRY`] per run-queue entry above it.
    refs: Cell<u32>,
    /// Set while the task sits in a run queue (see [`RunFlag`]).
    pub(crate) queued: RunFlag,
    /// A waker was cloned once: the block holds a strong count of `shared`
    /// from then on, since a waker can outlive the worker.
    escaped: AtomicBool,
    /// [`POLLING`], [`ABORT`] and [`DONE`]; the owning thread's alone.
    state: Cell<u8>,
    /// The worker the task runs on: alive while the task is polled, and
    /// while a waker exists once `escaped` is set.
    pub(crate) shared: *const WorkerShared,
    /// 1 while `refs` is not zero, plus one per waker (two billion at
    /// most: see [`clone_waker`](Self::clone_waker)).
    wakers: AtomicU32,
    /// The task's slot in its worker's table; set before the block is
    /// shared, never changed after.
    id: u32,
    /// How to poll the task, and how to give the block back.
    vtable: &'static Vtable,
    /// Where the task was spawned (see [`crate::observe`]).
    pub(crate) location: Location,
}

// Forty bytes, as before the run queue pointed here (the task's place in
// its block, and so which cache lines a small task spans, is unchanged).
// Not under loom, whose atomics are larger.
#[cfg(all(target_pointer_width = "64", not(loom)))]
const _: () = assert!(mem::size_of::<Head>() == 40);

impl Head {
    /// The task's slot in its worker's table.
    #[inline(always)]
    pub(crate) fn id(&self) -> usize {
        self.id as usize
    }

    /// Whether a waker of the task exists anywhere. With `false`, none can
    /// appear but through a poll of the task (see [`RunFlag::begin_poll_unshared`]).
    #[inline(always)]
    pub(crate) fn has_wakers(&self) -> bool {
        self.wakers.load(Ordering::Relaxed) != 1
    }

    /// A waker is cloned: one more count, and on the first clone a strong
    /// count of the worker's state for the block.
    ///
    /// # Safety
    ///
    /// Called with a waker of this block in hand, and on the first clone
    /// while the task is being polled (the borrowed waker of a poll is the
    /// only waker without a count of its own), so that `shared` is alive.
    #[inline(always)]
    pub(crate) unsafe fn clone_waker(&self) {
        let old = self.wakers.fetch_add(1, Ordering::Relaxed);
        // As `Arc` does: a count that wrapped would free the block under
        // its wakers. Two billion wakers of one task hold 32 GiB.
        if old > i32::MAX as u32 {
            std::process::abort();
        }
        if !self.escaped.load(Ordering::Relaxed) {
            // SAFETY: the caller's promise.
            unsafe { self.escape() };
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn escape(&self) {
        // Only the first clone counts the worker's state: two threads
        // cloning the borrowed waker at once elect one here.
        if !self.escaped.swap(true, Ordering::AcqRel) {
            // SAFETY: alive while the task is polled (the caller's promise
            // to `clone_waker`); released in `release` below.
            unsafe { Arc::increment_strong_count(self.shared) };
        }
    }

    /// A waker is dropped: gives the block back if it was the last
    /// reference of any kind.
    ///
    /// A pointer rather than `&self`: a reference passed as an argument
    /// must stay valid until the call returns, and this call may free the
    /// block (as `Arc`'s drop avoids too).
    ///
    /// # Safety
    ///
    /// Called once per waker count taken by [`clone_waker`](Self::clone_waker);
    /// `head` is not used after.
    #[inline(always)]
    pub(crate) unsafe fn drop_waker(head: NonNull<Head>) {
        // SAFETY: alive until this count is given back.
        let (wakers, free) = unsafe { (&(*head.as_ptr()).wakers, (*head.as_ptr()).vtable.free) };
        if wakers.fetch_sub(1, Ordering::Release) == 1 {
            // Whatever the other owners did with the block happens before
            // it is given back.
            #[cfg(not(giong_tsan))]
            std::sync::atomic::fence(Ordering::Acquire);
            // ThreadSanitizer does not model fences: the same acquire as a
            // load, as std's `Arc` does under it.
            #[cfg(giong_tsan)]
            wakers.load(Ordering::Acquire);
            // SAFETY: the last reference: `refs` reached zero (the value is
            // dropped) and no waker is left.
            unsafe { free(head) };
        }
    }

    /// One more run-queue entry points to this block.
    #[inline(always)]
    pub(crate) fn add_entry(&self) {
        // Sixteen million entries for one task: the queue would hold 128 MiB
        // of them. Checked all the same: a count that wrapped would free
        // the block under its entries.
        let refs = self.refs.get().checked_add(ENTRY);
        self.refs.set(refs.expect("run-queue entry count overflow"));
    }

    /// A run-queue entry is gone: gives the block back if it was the last
    /// reference of any kind.
    ///
    /// A pointer rather than `&self`, as for [`drop_waker`](Self::drop_waker).
    ///
    /// # Safety
    ///
    /// Called on the owning thread, once per [`add_entry`](Self::add_entry);
    /// `head` is not used after.
    #[inline(always)]
    pub(crate) unsafe fn drop_entry(head: NonNull<Head>) {
        // SAFETY: alive until this count is given back.
        let refs = unsafe { &(*head.as_ptr()).refs };
        let left = refs.get() - ENTRY;
        refs.set(left);
        if left == 0 {
            // SAFETY: no reference and no entry is left on this thread, so
            // the value was dropped when the last reference went.
            unsafe { Self::release(head) };
        }
    }

    /// Lets go of the count `refs` held in `wakers`, now that `refs` is
    /// zero: gives the block back if no waker is left.
    ///
    /// # Safety
    ///
    /// On the owning thread, with `refs` zero and the value dropped; `head`
    /// is not used after.
    #[cold]
    #[inline(never)]
    unsafe fn release(head: NonNull<Head>) {
        // SAFETY: alive until the count is given back.
        let (wakers, free) = unsafe { (&(*head.as_ptr()).wakers, (*head.as_ptr()).vtable.free) };
        // Without a read-modify-write when no waker is left: none can be
        // made any more (the task cannot be polled), so nobody else can
        // touch the count.
        if wakers.load(Ordering::Acquire) == 1 || wakers.fetch_sub(1, Ordering::AcqRel) == 1 {
            // SAFETY: the last reference of any kind.
            unsafe { free(head) };
        }
    }

    /// Whether a run-queue entry for this task is stale: the executor has
    /// let go of the task ([`DONE`]). (Or the task is being polled, which
    /// no entry finds: a worker polls one task at a time.)
    #[inline(always)]
    pub(crate) fn is_gone(&self) -> bool {
        self.state.get() != 0
    }

    /// The task's poll begins.
    #[inline(always)]
    pub(crate) fn begin_poll(&self) {
        self.state.set(POLLING);
    }

    /// Whether an abort was asked for during the poll that just returned
    /// (the caller then lets go of the task).
    #[inline(always)]
    pub(crate) fn aborted_in_poll(&self) -> bool {
        self.state.get() != POLLING
    }

    /// The task's poll is over and the task goes on: the entry the poll
    /// came through gives its count back. The executor's reference remains
    /// (the task was not let go of), so the block stays.
    #[inline(always)]
    pub(crate) fn end_poll(&self) {
        self.state.set(0);
        let refs = self.refs.get();
        debug_assert!(refs & OWNERS != 0 && refs >= ENTRY);
        self.refs.set(refs - ENTRY);
    }

    /// An abort of the task: `true` if the task is being polled, and the
    /// executor lets go of it when the poll returns; `false` if the caller
    /// is to take it from the worker's table and drop it.
    #[inline]
    pub(crate) fn abort_in_poll(&self) -> bool {
        let state = self.state.get();
        if state & POLLING != 0 {
            self.state.set(state | ABORT);
        }
        state & POLLING != 0
    }

    /// The executor lets go of the task: run-queue entries left for it are
    /// stale from here on.
    #[inline(always)]
    pub(crate) fn set_done(&self) {
        self.state.set(DONE);
    }

    /// Polls the task in the block `head` is the head of.
    ///
    /// # Safety
    ///
    /// `head` points to the head of a block made by [`TaskBox::task`],
    /// with the provenance of the whole block (from
    /// [`TaskBox::head_ptr`]: a waker's or a run-queue entry's pointer),
    /// on the owning thread; the block's value is alive (a reference of the
    /// owning thread exists) for the whole call.
    #[inline(always)]
    pub(crate) unsafe fn poll(head: NonNull<Head>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: the caller's promise.
        unsafe { ((*head.as_ptr()).vtable.poll)(head, cx) }
    }

    /// Lets go of the worker's state, if the block holds a count of it.
    ///
    /// # Safety
    ///
    /// The block's last reference is going away.
    #[inline(always)]
    unsafe fn release_worker(&self) {
        if self.escaped.load(Ordering::Relaxed) {
            // SAFETY: counted in `escape`, once.
            unsafe { Arc::decrement_strong_count(self.shared) };
        }
    }
}

/// [`Vtable::free`] for a block made as a `Block<T>`.
unsafe fn free_block<T>(head: NonNull<Head>) {
    let layout = Layout::new::<Block<T>>();
    // SAFETY: the caller is the block's last reference. A waker: the block
    // holds a count of the worker's state (`Head::escape`) until
    // `release_worker`. A reference or a run-queue entry of the owning
    // thread: its worker is alive (and `shared` is not read at all for a
    // block that no worker runs, whose `escaped` is never set: the null of
    // the tests' boxes).
    let here = unsafe {
        let head = head.as_ref();
        let here = !head.escaped.load(Ordering::Relaxed)
            || crate::runtime::current_uid() == (*head.shared).uid;
        head.release_worker();
        here
    };
    if here {
        // On the thread that took it, as when the task's own references
        // go last.
        give(head.cast(), layout);
    } else {
        // Kept only by a thread whose cache knows the size.
        give_known(head.cast(), layout);
    }
}

/// What a [`TaskBox`] points to: the shared [`Head`] and the value.
///
/// `repr(C)`, as std's `RcBox` is: the head stays at the block's start (a
/// waker's pointer is the block's), and the value the last field, so the
/// layout of a `Block<dyn Trait>` (`Layout::for_value`, used to give the
/// block back) is that of the `Block<C>` it was made as.
#[repr(C)]
pub(crate) struct Block<T: ?Sized> {
    head: Head,
    pub(crate) value: T,
}

/// A spawned task in a block of this thread's cache, with its wakers'
/// state in the block's [`Head`] (see the module's documentation).
///
/// `!Send` and `!Sync` like `Rc` (through `NonNull`), so every clone is
/// dropped on the thread that made the first one.
pub(crate) struct TaskBox<T: ?Sized> {
    ptr: NonNull<Block<T>>,
    /// Owns a `T` (for the drop check).
    _owns: PhantomData<Block<T>>,
}

impl<T: Runnable> TaskBox<T> {
    /// The task `make` returns, in a block of its own, made where it is to
    /// live: written into the block as it is made rather than made on the
    /// stack and copied there (two calls to `memcpy` for a spawned task).
    /// `make` must not panic (the block would be lost to the cache, not
    /// freed twice). `id` and `shared` are the task's slot and worker, for
    /// its wakers, and `location` where it was spawned; the task starts out
    /// queued.
    #[inline(always)]
    pub(crate) fn task(
        id: usize,
        shared: *const WorkerShared,
        location: Location,
        make: impl FnOnce() -> T,
    ) -> Self {
        Self::with_vtable(&Tables::<T>::TASK, id, shared, location, make)
    }
}

impl<T> TaskBox<T> {
    /// A value that is not a task, in a block of its own: for the tests of
    /// the box itself.
    #[cfg(test)]
    pub(crate) fn with(id: usize, shared: *const WorkerShared, make: impl FnOnce() -> T) -> Self {
        let location = std::panic::Location::caller();
        Self::with_vtable(&Tables::<T>::PLAIN, id, shared, location, make)
    }

    /// `vtable` is one of [`Tables<T>`]'s: it frees the block as a
    /// `Block<T>`.
    #[inline(always)]
    fn with_vtable(
        vtable: &'static Vtable,
        id: usize,
        shared: *const WorkerShared,
        location: Location,
        make: impl FnOnce() -> T,
    ) -> Self {
        let layout = Layout::new::<Block<T>>();
        let ptr = take(layout).cast::<Block<T>>();
        // SAFETY: `ptr` is valid for writes of a `Block<T>` and aligned for
        // it (it was allocated with its layout). The fields are written one
        // by one, so that the value goes straight into the block instead of
        // into a `Block` on the stack that is then copied there.
        unsafe {
            let p = ptr.as_ptr();
            ptr::addr_of_mut!((*p).head).write(Head {
                refs: Cell::new(OWNER),
                queued: RunFlag::new(true),
                escaped: AtomicBool::new(false),
                state: Cell::new(0),
                shared,
                wakers: AtomicU32::new(1),
                id: u32::try_from(id).expect("more than 4 billion tasks on one worker"),
                vtable,
                location,
            });
            ptr::addr_of_mut!((*p).value).write(make());
        }
        Self {
            ptr,
            _owns: PhantomData,
        }
    }

    /// Sets the task's slot ([`Head::id`]).
    ///
    /// # Safety
    ///
    /// No other reference to the block exists (no clone, no waker): it was
    /// just made.
    #[inline(always)]
    pub(crate) unsafe fn set_id(&mut self, id: usize) {
        let id = u32::try_from(id).expect("more than 4 billion tasks on one worker");
        // SAFETY: the caller's promise; the block holds a `Block<T>`.
        unsafe { ptr::addr_of_mut!((*self.ptr.as_ptr()).head.id).write(id) };
    }

    /// The same box, as one of an unsized type (a trait object): `cast`
    /// turns the pointer into the unsized one, as `p as *mut Block<dyn
    /// Trait>` does.
    ///
    /// # Safety
    ///
    /// `cast` returns its argument, unsized: the same address, the same
    /// value.
    #[inline(always)]
    pub(crate) unsafe fn unsize<U: ?Sized>(
        self,
        cast: impl FnOnce(*mut Block<T>) -> *mut Block<U>,
    ) -> TaskBox<U> {
        let this = mem::ManuallyDrop::new(self);
        let ptr = cast(this.ptr.as_ptr());
        TaskBox {
            // SAFETY: the same address as `this.ptr` (the caller's promise),
            // which is not null.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
            _owns: PhantomData,
        }
    }
}

// The value never moves with the box (it stays in its block), as with `Rc`.
impl<T: ?Sized> Unpin for TaskBox<T> {}

impl<T: ?Sized> TaskBox<T> {
    /// The block's start, where its head is.
    #[inline(always)]
    pub(crate) fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr().cast::<u8>()
    }

    /// The block's head, which the task's wakers point to.
    #[inline(always)]
    pub(crate) fn head(&self) -> &Head {
        &self.block().head
    }

    /// The head as a pointer with the block's own provenance, for a waker
    /// to carry. Not one made from [`head`](Self::head): a pointer from a
    /// shared reference may only read through it (Stacked Borrows), and the
    /// last waker gives the block back through its pointer.
    #[inline(always)]
    pub(crate) fn head_ptr(&self) -> NonNull<Head> {
        self.ptr.cast()
    }

    #[inline(always)]
    fn block(&self) -> &Block<T> {
        // SAFETY: the block holds a `Block<T>` for as long as a reference
        // to it (this one) exists.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: ?Sized> Clone for TaskBox<T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        let refs = &self.head().refs;
        // A task has two references (the executor's and its handle's); a
        // count that ran into the entries' bits would free the block under
        // its owners.
        let n = refs.get();
        assert!(n & OWNERS != OWNERS, "TaskBox count overflow");
        refs.set(n + OWNER);
        Self {
            ptr: self.ptr,
            _owns: PhantomData,
        }
    }
}

impl<T: ?Sized> Deref for TaskBox<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        &self.block().value
    }
}

impl<T: ?Sized> Drop for TaskBox<T> {
    #[inline(always)]
    fn drop(&mut self) {
        let head = self.head();
        let refs = head.refs.get() - OWNER;
        if refs & OWNERS != 0 {
            head.refs.set(refs);
            return;
        }
        // The layout the block was taken with: the value's size and
        // alignment are those of the type it was made as.
        let layout = Layout::for_value(self.block());
        // Lets go of the block even when the value's destructor panics.
        let _release = Release(self.ptr.cast(), layout);
        // SAFETY: this was the last reference of this thread: the value is
        // dropped once, in place, and not read again; wakers and run-queue
        // entries reach only the head.
        unsafe { ptr::drop_in_place(ptr::addr_of_mut!((*self.ptr.as_ptr()).value)) };
    }
}

/// Lets go of the last reference of the owning thread when dropped, even
/// while a panic unwinds: the count it held in `refs` and, unless a
/// run-queue entry still points to the block (its `drop_entry` then does
/// this), the count `refs` held in `wakers`, which gives the block back if
/// no waker is left.
struct Release(NonNull<Head>, Layout);

impl Drop for Release {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: the head of a block whose value was dropped; this is the
        // last reference `refs` counted. Taken off only now: what the
        // value's destructor did with the block's entries is in the count.
        let head = unsafe { self.0.as_ref() };
        let refs = head.refs.get() - OWNER;
        head.refs.set(refs);
        if refs != 0 {
            return;
        }
        // Without a read-modify-write when no waker is left: none can be
        // made any more (the task cannot be polled), so nobody else can
        // touch the count.
        if head.wakers.load(Ordering::Acquire) == 1
            || head.wakers.fetch_sub(1, Ordering::AcqRel) == 1
        {
            // SAFETY: the last reference of any kind.
            unsafe { head.release_worker() };
            give(self.0.cast(), self.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{self, AssertUnwindSafe};
    use std::rc::Rc;

    struct Counted(Rc<Cell<usize>>, [u8; 100]);

    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    trait Named {
        fn name(&self) -> usize;
    }

    impl Named for Counted {
        fn name(&self) -> usize {
            self.1[0] as usize
        }
    }

    fn new_box<T>(value: T) -> TaskBox<T> {
        TaskBox::with(0, ptr::null(), || value)
    }

    fn free_blocks(layout: Layout) -> usize {
        with_cache(|c| {
            c.sizes
                .iter()
                .find(|b| b.layout == layout)
                .map_or(0, |b| b.free.len())
        })
        .unwrap()
    }

    #[test]
    fn drops_once_when_the_last_reference_goes_and_reuses_the_block() {
        let drops = Rc::new(Cell::new(0));
        let a = new_box(Counted(drops.clone(), [7; 100]));
        let first = a.ptr.cast::<u8>();
        let b = a.clone();
        drop(a);
        assert_eq!(drops.get(), 0);
        assert_eq!(b.1[0], 7);
        drop(b);
        assert_eq!(drops.get(), 1);
        // The next box of the same size gets the same block.
        let c = new_box(Counted(drops.clone(), [8; 100]));
        assert_eq!(c.ptr.cast::<u8>(), first);
        drop(c);
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn unsized_boxes_free_the_block_with_its_layout() {
        let layout = Layout::new::<Block<Counted>>();
        let drops = Rc::new(Cell::new(0));
        let before = free_blocks(layout);
        let a = new_box(Counted(drops.clone(), [3; 100]));
        let b = a.clone();
        // SAFETY: the cast only unsizes.
        let dyn_a: TaskBox<dyn Named> = unsafe { a.unsize(|p| p as *mut Block<dyn Named>) };
        assert_eq!(dyn_a.name(), 3);
        drop(b);
        assert_eq!(drops.get(), 0);
        drop(dyn_a);
        assert_eq!(drops.get(), 1);
        assert_eq!(free_blocks(layout), before + 1);
    }

    #[test]
    fn a_run_queue_entry_keeps_the_block_but_not_the_value() {
        let layout = Layout::new::<Block<Counted>>();
        let drops = Rc::new(Cell::new(0));
        let before = free_blocks(layout);
        let a = new_box(Counted(drops.clone(), [1; 100]));
        let head = a.head_ptr();
        a.head().add_entry();
        a.head().add_entry();
        let b = a.clone();
        drop(a);
        assert_eq!(drops.get(), 0);
        drop(b);
        // The value went with the last reference; the block waits for the
        // entries, and is not handed out meanwhile.
        assert_eq!(drops.get(), 1);
        assert_eq!(free_blocks(layout), before);
        // SAFETY: the two counts taken above, given back once each.
        unsafe { Head::drop_entry(head) };
        assert_eq!(free_blocks(layout), before);
        // SAFETY: the second of the two counts; the block is live until it.
        unsafe { Head::drop_entry(head) };
        assert_eq!(free_blocks(layout), before + 1);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn an_entry_that_goes_first_leaves_the_block_to_its_references() {
        let layout = Layout::new::<Block<Counted>>();
        let drops = Rc::new(Cell::new(0));
        let before = free_blocks(layout);
        let a = new_box(Counted(drops.clone(), [2; 100]));
        a.head().add_entry();
        // SAFETY: the count taken above.
        unsafe { Head::drop_entry(a.head_ptr()) };
        assert_eq!(drops.get(), 0);
        assert_eq!(a.1[0], 2);
        assert_eq!(free_blocks(layout), before);
        // A poll through an entry, of a task that goes on.
        a.head().add_entry();
        assert!(!a.head().is_gone());
        a.head().begin_poll();
        assert!(a.head().is_gone());
        assert!(!a.head().aborted_in_poll());
        a.head().end_poll();
        assert!(!a.head().is_gone());
        drop(a);
        assert_eq!(drops.get(), 1);
        assert_eq!(free_blocks(layout), before + 1);
    }

    #[test]
    fn an_abort_during_a_poll_is_only_marked() {
        let a = new_box([0u8; 24]);
        let head = a.head();
        // Not being polled: the caller drops the task itself.
        assert!(!head.abort_in_poll());
        assert!(!head.is_gone());
        head.begin_poll();
        assert!(!head.aborted_in_poll());
        assert!(head.abort_in_poll());
        assert!(head.aborted_in_poll());
        head.set_done();
        assert!(head.is_gone());
    }

    #[test]
    fn an_entry_gives_the_block_back_after_a_value_that_panicked_in_drop() {
        struct Bomb(#[allow(dead_code)] [u8; 56]);
        impl Drop for Bomb {
            fn drop(&mut self) {
                panic!("boom");
            }
        }
        let layout = Layout::new::<Block<Bomb>>();
        let before = free_blocks(layout);
        let a = new_box(Bomb([0; 56]));
        let head = a.head_ptr();
        a.head().add_entry();
        assert!(panic::catch_unwind(AssertUnwindSafe(|| drop(a))).is_err());
        assert_eq!(free_blocks(layout), before);
        // SAFETY: the count taken above.
        unsafe { Head::drop_entry(head) };
        assert_eq!(free_blocks(layout), before + 1);
    }

    #[test]
    fn gives_the_block_back_when_the_value_panics_in_drop() {
        struct Bomb(#[allow(dead_code)] [u8; 48]);
        impl Drop for Bomb {
            fn drop(&mut self) {
                panic!("boom");
            }
        }
        let layout = Layout::new::<Block<Bomb>>();
        let before = free_blocks(layout);
        let a = new_box(Bomb([0; 48]));
        assert!(panic::catch_unwind(AssertUnwindSafe(|| drop(a))).is_err());
        assert_eq!(free_blocks(layout), before + 1);
    }

    #[test]
    fn keeps_a_bounded_number_of_blocks() {
        // 32 KiB and a count: 7 fit in KEEP_BYTES.
        let layout = Layout::new::<Block<[u8; 32 * 1024]>>();
        let boxes: Vec<_> = (0..10).map(|_| new_box([0u8; 32 * 1024])).collect();
        drop(boxes);
        assert_eq!(free_blocks(layout), KEEP_BYTES / layout.size());
        // A task larger than KEEP_BYTES is not kept.
        let huge = Layout::new::<Block<[u8; KEEP_BYTES]>>();
        drop(TaskBox::with(0, ptr::null(), || [0u8; KEEP_BYTES]));
        assert_eq!(free_blocks(huge), 0);
    }

    #[test]
    fn release_gives_every_free_block_back() {
        let layout = Layout::new::<Block<[u8; 200]>>();
        let boxes: Vec<_> = (0..4).map(|_| new_box([0u8; 200])).collect();
        drop(boxes);
        assert!(free_blocks(layout) >= 4);
        release();
        assert_eq!(free_blocks(layout), 0);
        assert_eq!(with_cache(|c| c.bytes).unwrap(), 0);
        // And the cache works again after.
        drop(new_box([0u8; 200]));
        assert_eq!(free_blocks(layout), 1);
    }

    #[test]
    fn shared_blocks_come_back_only_to_a_thread_that_takes_them() {
        #[allow(dead_code)]
        struct Odd([u8; 1912]);
        let layout = Layout::new::<Odd>();
        // A thread that never took a block of this size gives it to the
        // allocator, and its cache does not learn the size.
        struct Block(NonNull<u8>);
        // SAFETY: a block of the global allocator, which any thread may
        // free; nothing else holds it.
        unsafe impl Send for Block {}
        let block = Block(take_shared(layout));
        std::thread::spawn(move || {
            let block = block;
            give_known(block.0, layout);
            assert_eq!(free_blocks(layout), 0);
            assert!(with_cache(|c| c.sizes.iter().all(|b| b.layout != layout)).unwrap());
        })
        .join()
        .unwrap();
        // This thread took one, so it keeps what it frees.
        let before = free_blocks(layout);
        give_known(take_shared(layout), layout);
        assert_eq!(free_blocks(layout), before + 1);
        // And hands the same block out again.
        let again = take_shared(layout);
        assert_eq!(free_blocks(layout), before);
        give_known(again, layout);
    }

    #[test]
    fn keeps_no_more_than_the_total_whatever_the_sizes() {
        // Five sizes of about 32 KiB, 8 blocks each: 7 per size would fit in
        // KEEP_BYTES, but only KEEP_TOTAL in all.
        fn burst<const N: usize>() {
            let boxes: Vec<_> = (0..8).map(|_| new_box([0u8; N])).collect();
            drop(boxes);
        }
        burst::<{ 32 * 1024 }>();
        burst::<{ 32 * 1024 + 8 }>();
        burst::<{ 32 * 1024 + 16 }>();
        burst::<{ 32 * 1024 + 24 }>();
        burst::<{ 32 * 1024 + 32 }>();
        let total = with_cache(|c| c.bytes).unwrap();
        assert!(total <= KEEP_TOTAL, "{total} bytes kept");
    }
}

#[cfg(all(test, loom))]
mod models {
    //! The counts of a task's block ([`Head`]) under loom: the owning
    //! thread lets go of its references, and of the run-queue entries that
    //! point to the block, while wakers are dropped on other threads, and
    //! the block must be given back exactly once, after the value was
    //! dropped and after every waker's last use of the worker's state. A
    //! mirror of `Release`, `Head::release` and
    //! `Head::{clone_waker, drop_waker}` with loom's atomics (the real ones
    //! are std's): loom reports a data race on the cells below if an
    //! ordering is too weak.
    //!
    //! The owning thread's own count (`Head::refs`: references and entries)
    //! is a plain cell that no other thread reads, so the model has only
    //! what it comes to: the value is dropped when the last reference
    //! goes, and the count held in `wakers` is let go of when the last of
    //! the references and entries goes, at once (`Release`) or, with an
    //! entry left in a run queue, some polls later (`Head::release`).
    //!
    //! `RUSTFLAGS="--cfg loom" cargo test --release --lib taskbox::models`

    use loom::cell::UnsafeCell;
    use loom::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
    use loom::sync::Arc;
    use loom::thread;

    struct Block {
        wakers: AtomicUsize,
        escaped: AtomicBool,
        /// The worker's state the block holds once a waker escaped.
        worker: UnsafeCell<Option<Arc<AtomicUsize>>>,
        /// The task's value: dropped by the owning thread.
        value: UnsafeCell<u64>,
        /// The head's plain fields (`vtable`, `id`, `shared`): read by a waker
        /// before its count goes, written again when the block is reused.
        plain: UnsafeCell<u64>,
        freed: AtomicUsize,
    }

    impl Block {
        /// `Head::clone_waker`, from the waker lent to a poll (the owning
        /// thread, while the worker is alive).
        fn clone_waker(&self, worker: &Arc<AtomicUsize>) {
            self.wakers.fetch_add(1, Ordering::Relaxed);
            if !self.escaped.load(Ordering::Relaxed) && !self.escaped.swap(true, Ordering::AcqRel) {
                self.worker
                    .with_mut(|w| unsafe { *w = Some(worker.clone()) });
            }
        }

        /// A waker's use of the worker's state, then `Head::drop_waker`.
        fn wake_and_drop(&self, worker: &AtomicUsize) {
            worker.fetch_add(1, Ordering::Relaxed);
            let _free = self.plain.with(|p| unsafe { *p });
            if self.wakers.fetch_sub(1, Ordering::Release) == 1 {
                fence(Ordering::Acquire);
                self.free();
            }
        }

        /// `TaskBox`'s drop of the last reference of the owning thread:
        /// the value goes.
        fn drop_value(&self) {
            self.value.with_mut(|v| unsafe { *v = 0 });
        }

        /// `Release` (the last reference, with no run-queue entry left)
        /// or `Head::release` (the last entry, after the references).
        fn release(&self) {
            if self.wakers.load(Ordering::Acquire) == 1
                || self.wakers.fetch_sub(1, Ordering::AcqRel) == 1
            {
                self.free();
            }
        }

        fn free(&self) {
            // What the owning thread did to the value happens before.
            self.value.with(|v| assert_eq!(unsafe { *v }, 0));
            self.worker.with_mut(|w| unsafe { (*w).take() });
            // The block taken again by a spawn: its head written anew.
            self.plain.with_mut(|p| unsafe { *p = 0 });
            self.freed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `foreign` wakers on other threads; with `entry`, a run-queue entry
    /// outlives the owning thread's references, and gives the block back
    /// when its turn comes.
    fn model(foreign: usize, entry: bool) {
        loom::model(move || {
            let worker = Arc::new(AtomicUsize::new(0));
            let block = Arc::new(Block {
                wakers: AtomicUsize::new(1),
                escaped: AtomicBool::new(false),
                worker: UnsafeCell::new(None),
                value: UnsafeCell::new(7),
                plain: UnsafeCell::new(1),
                freed: AtomicUsize::new(0),
            });
            let threads: Vec<_> = (0..foreign)
                .map(|_| {
                    block.clone_waker(&worker);
                    // The worker's state as the waker reaches it: through
                    // the block's count (the real code keeps a raw pointer).
                    let w = block.worker.with(|w| unsafe { (*w).clone() }).unwrap();
                    let b = block.clone();
                    thread::spawn(move || b.wake_and_drop(&w))
                })
                .collect();
            block.drop_value();
            if entry {
                // The worker goes on (other tasks' polls) until the stale
                // entry's turn.
                thread::yield_now();
            }
            block.release();
            for t in threads {
                t.join().unwrap();
            }
            assert_eq!(block.freed.load(Ordering::Relaxed), 1);
            block.worker.with(|w| assert!(unsafe { (*w).is_none() }));
        });
    }

    #[test]
    fn one_waker_on_another_thread() {
        model(1, false);
    }

    #[test]
    fn two_wakers_on_other_threads() {
        model(2, false);
    }

    #[test]
    fn one_waker_on_another_thread_and_a_run_queue_entry() {
        model(1, true);
    }

    #[test]
    fn two_wakers_on_other_threads_and_a_run_queue_entry() {
        model(2, true);
    }
}
