//! Spawned tasks' memory, in blocks the worker reuses.
//!
//! Each spawn takes one block, which holds the task's future and the slot
//! its result goes to; the block is free again once both the executor and
//! the [`JoinHandle`](crate::JoinHandle) have let go of it. Tasks often come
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
//! without weak references, whose memory comes from [`take`] and goes back
//! through [`give`]. (`Rc` cannot take its memory from anywhere but the
//! global allocator on stable Rust, `Rc::new_in` included.)

use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::mem;
use std::ops::Deref;
use std::ptr::{self, NonNull};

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

/// What a [`TaskBox`] points to: its count and its value, in one block.
///
/// `repr(C)`, as std's `RcBox` is: the value stays the last field, so the
/// layout of a `Shared<dyn Trait>` (`Layout::for_value`, used to give the
/// block back) is that of the `Shared<C>` it was made as.
#[repr(C)]
pub(crate) struct Shared<T: ?Sized> {
    refs: Cell<usize>,
    value: T,
}

/// A reference-counted task in a block of this thread's cache: an `Rc`
/// without weak references (see the module's documentation).
///
/// `!Send` and `!Sync` like `Rc` (through `NonNull`), so every clone is
/// dropped on the thread that made the first one.
pub(crate) struct TaskBox<T: ?Sized> {
    ptr: NonNull<Shared<T>>,
    /// Owns a `T` (for the drop check).
    _owns: PhantomData<Shared<T>>,
}

impl<T> TaskBox<T> {
    /// `value` in a block of its own.
    #[inline(always)]
    pub(crate) fn new(value: T) -> Self {
        Self::with(|| value)
    }

    /// The value `make` returns, in a block of its own, made where it is to
    /// live: written into the block as it is made rather than made on the
    /// stack and copied there (two calls to `memcpy` for a spawned task).
    /// `make` must not panic (the block would be lost to the cache, not
    /// freed twice).
    #[inline(always)]
    pub(crate) fn with(make: impl FnOnce() -> T) -> Self {
        // Never zero-sized: the count is part of it.
        let layout = Layout::new::<Shared<T>>();
        let ptr = take(layout).cast::<Shared<T>>();
        // SAFETY: `ptr` is valid for writes of a `Shared<T>` and aligned
        // for it (it was allocated with its layout). The fields are written
        // one by one, so that the value goes straight into the block instead
        // of into a `Shared` on the stack that is then copied there.
        unsafe {
            let p = ptr.as_ptr();
            ptr::addr_of_mut!((*p).refs).write(Cell::new(1));
            ptr::addr_of_mut!((*p).value).write(make());
        }
        Self {
            ptr,
            _owns: PhantomData,
        }
    }

    /// The same box, as one of an unsized type (a trait object): `cast`
    /// turns the pointer into the unsized one, as `p as *mut Shared<dyn
    /// Trait>` does.
    ///
    /// # Safety
    ///
    /// `cast` returns its argument, unsized: the same address, the same
    /// value.
    #[inline(always)]
    pub(crate) unsafe fn unsize<U: ?Sized>(
        self,
        cast: impl FnOnce(*mut Shared<T>) -> *mut Shared<U>,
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
    /// Starts loading the block's first two cache lines, the count and
    /// the value's start (see [`crate::sys::prefetch`]).
    #[inline(always)]
    pub(crate) fn prefetch(&self) {
        let p = self.ptr.as_ptr().cast::<u8>();
        crate::sys::prefetch(p);
        crate::sys::prefetch(p.wrapping_add(64));
    }

    #[inline(always)]
    fn shared(&self) -> &Shared<T> {
        // SAFETY: the block holds a `Shared<T>` for as long as a reference
        // to it (this one) exists.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: ?Sized> Clone for TaskBox<T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        let refs = &self.shared().refs;
        // A task has two references (the executor's and its handle's); a
        // count that wrapped would free the block under its owners.
        let n = refs.get().checked_add(1).expect("TaskBox count overflow");
        refs.set(n);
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
        &self.shared().value
    }
}

impl<T: ?Sized> Drop for TaskBox<T> {
    #[inline(always)]
    fn drop(&mut self) {
        let shared = self.shared();
        let refs = shared.refs.get() - 1;
        if refs != 0 {
            shared.refs.set(refs);
            return;
        }
        // The layout `new` took the block with: the value's size and
        // alignment are those of the type it was made as.
        let layout = Layout::for_value(shared);
        // Gives the block back even when the value's destructor panics.
        let _release = Release(self.ptr.cast(), layout);
        // SAFETY: this was the last reference: the value is dropped once,
        // in place, and the block is not read again before it is given
        // back.
        unsafe { ptr::drop_in_place(self.ptr.as_ptr()) };
    }
}

/// Gives a block back when dropped, even while a panic unwinds.
struct Release(NonNull<u8>, Layout);

impl Drop for Release {
    #[inline(always)]
    fn drop(&mut self) {
        give(self.0, self.1);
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
        let a = TaskBox::new(Counted(drops.clone(), [7; 100]));
        let first = a.ptr.cast::<u8>();
        let b = a.clone();
        drop(a);
        assert_eq!(drops.get(), 0);
        assert_eq!(b.1[0], 7);
        drop(b);
        assert_eq!(drops.get(), 1);
        // The next box of the same size gets the same block.
        let c = TaskBox::new(Counted(drops.clone(), [8; 100]));
        assert_eq!(c.ptr.cast::<u8>(), first);
        drop(c);
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn unsized_boxes_free_the_block_with_its_layout() {
        let layout = Layout::new::<Shared<Counted>>();
        let drops = Rc::new(Cell::new(0));
        let before = free_blocks(layout);
        let a = TaskBox::new(Counted(drops.clone(), [3; 100]));
        let b = a.clone();
        // SAFETY: the cast only unsizes.
        let dyn_a: TaskBox<dyn Named> = unsafe { a.unsize(|p| p as *mut Shared<dyn Named>) };
        assert_eq!(dyn_a.name(), 3);
        drop(b);
        assert_eq!(drops.get(), 0);
        drop(dyn_a);
        assert_eq!(drops.get(), 1);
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
        let layout = Layout::new::<Shared<Bomb>>();
        let before = free_blocks(layout);
        let a = TaskBox::new(Bomb([0; 48]));
        assert!(panic::catch_unwind(AssertUnwindSafe(|| drop(a))).is_err());
        assert_eq!(free_blocks(layout), before + 1);
    }

    #[test]
    fn keeps_a_bounded_number_of_blocks() {
        // 32 KiB and a count: 7 fit in KEEP_BYTES.
        let layout = Layout::new::<Shared<[u8; 32 * 1024]>>();
        let boxes: Vec<_> = (0..10).map(|_| TaskBox::new([0u8; 32 * 1024])).collect();
        drop(boxes);
        assert_eq!(free_blocks(layout), KEEP_BYTES / layout.size());
        // A task larger than KEEP_BYTES is not kept.
        let huge = Layout::new::<Shared<[u8; KEEP_BYTES]>>();
        drop(TaskBox::with(|| [0u8; KEEP_BYTES]));
        assert_eq!(free_blocks(huge), 0);
    }

    #[test]
    fn release_gives_every_free_block_back() {
        let layout = Layout::new::<Shared<[u8; 200]>>();
        let boxes: Vec<_> = (0..4).map(|_| TaskBox::new([0u8; 200])).collect();
        drop(boxes);
        assert!(free_blocks(layout) >= 4);
        release();
        assert_eq!(free_blocks(layout), 0);
        assert_eq!(with_cache(|c| c.bytes).unwrap(), 0);
        // And the cache works again after.
        drop(TaskBox::new([0u8; 200]));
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
            let boxes: Vec<_> = (0..8).map(|_| TaskBox::new([0u8; N])).collect();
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
