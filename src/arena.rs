//! [`Arena`]: memory for one request, given back all at once.
//!
//! Built only with the `allocator-api` feature, which needs Rust 1.100 (the
//! first release with a stable [`Allocator`] trait); the rest of giong stays
//! on its minimum Rust.
//!
//! A request that reads rows from a database or a response from another
//! service makes a handful of small allocations that all live until the
//! request ends: the rows' buffers, the list of rows, a body. An arena serves
//! them by moving a pointer forward in a block of memory it owns, and gives
//! the block back when the request is done, in one step instead of one
//! `free` per allocation. Its blocks come from caches of this thread's,
//! bounded in bytes, so a request that fits in the first block calls the
//! global allocator not at all.
//!
//! ```
//! use giong::arena::Arena;
//!
//! let arena = Arena::new();
//! let mut names: Vec<&str, Arena> = Vec::new_in(arena.clone());
//! names.push("ada");
//! names.push("grace");
//! assert_eq!(names.len(), 2);
//! // The memory goes back when the arena and every collection in it are
//! // dropped.
//! ```
//!
//! The database clients take one in their `query_in` methods
//! (`giong_postgres::Client::query_in`, `giong_mysql::Client::query_in`),
//! which put a result's rows in it.
//!
//! # What it does and does not do
//!
//! - **Freeing is deferred.** Memory freed inside an arena is reused only
//!   when it was the last allocation (so a growing `Vec` that is the last
//!   thing allocated grows in place); otherwise it is held until the arena
//!   is dropped. An arena is for memory that lives about as long as a
//!   request, not for a long-lived collection that grows and shrinks.
//! - **One thread.** An `Arena` is neither `Send` nor `Sync`, like the
//!   tasks of a giong worker: it is made, used and dropped on one worker.
//! - **Clones share it.** [`Arena::clone`] is a counted reference to the
//!   same memory; the memory goes back when the last clone is dropped, so a
//!   collection that keeps a clone can never outlive its memory.
//! - **Bounded.** The blocks an arena takes grow by doubling, from 4 KiB
//!   (or [`with_capacity`](Arena::with_capacity)) up to 1 MiB each; an
//!   allocation larger than that gets a block of its own size. A thread
//!   keeps at most 64 free first blocks (256 KiB), and its cache of other
//!   free blocks, shared with spawned tasks, at most 512 KiB.

use std::alloc::{AllocError, Allocator, Layout};
use std::cell::Cell;
use std::fmt;
use std::mem;
use std::ptr::{self, NonNull};

use crate::taskbox;

/// The size of an arena's first block, unless
/// [`with_capacity`](Arena::with_capacity) asks for more.
const FIRST: usize = 4096;
/// The largest block an arena grows to by doubling.
const LARGEST: usize = 1 << 20;
/// The alignment of every block: enough for any type the clients put in an
/// arena; an allocation that needs more is aligned inside its block.
const BLOCK_ALIGN: usize = 16;

/// At the start of every block after the first: the block before it in the
/// list, and the block's size, to give it back.
#[repr(C)]
struct Link {
    next: *mut Link,
    size: usize,
}

/// At the start of the first block: the arena's state. All `Cell`s, since
/// every clone of the arena reaches it through a shared reference.
#[repr(C)]
struct Header {
    /// The clones of the arena alive.
    refs: Cell<usize>,
    /// The next free byte of the current block.
    next: Cell<*mut u8>,
    /// The end of the current block.
    end: Cell<*mut u8>,
    /// The blocks after the first, the most recent first.
    more: Cell<*mut Link>,
    /// The size of the first block.
    first_size: usize,
    /// The size of the most recent block, which the next one doubles.
    last_size: Cell<usize>,
    /// Bytes taken by all the blocks, headers included.
    bytes: Cell<usize>,
}

/// Memory for one request, served by moving a pointer forward and given
/// back all at once (see the [module documentation](self)).
///
/// It implements [`Allocator`], so a `Vec<T, Arena>` or a `Box<T, Arena>`
/// keeps its contents in it. `Clone` is cheap (a count); every clone uses
/// the same memory.
pub struct Arena {
    header: NonNull<Header>,
}

impl Arena {
    /// An arena with a first block of 4 KiB, from this thread's cache when
    /// one is free there.
    #[inline]
    pub fn new() -> Self {
        Self::with_size(FIRST)
    }

    /// An arena whose first block holds at least `bytes` bytes: for a request
    /// known to need more than 4 KiB, so that it does not grow block by
    /// block. Rounded up to a power of two; at most 1 MiB is taken up
    /// front (the arena grows past that as it is used).
    pub fn with_capacity(bytes: usize) -> Self {
        let wanted = bytes.saturating_add(mem::size_of::<Header>()).min(LARGEST);
        Self::with_size(wanted.next_power_of_two().max(FIRST))
    }

    fn with_size(size: usize) -> Self {
        let block = if size == FIRST {
            take_first()
        } else {
            take_block(size)
        };
        let header = block.cast::<Header>();
        // SAFETY: `block` is valid for writes of `size` bytes, aligned to
        // `BLOCK_ALIGN`, which is at least the alignment of `Header`, and
        // `size` (at least `FIRST`) is larger than a `Header`. The free
        // space starts after the header and ends with the block, so both
        // pointers stay inside it.
        unsafe {
            let start = block.as_ptr();
            header.as_ptr().write(Header {
                refs: Cell::new(1),
                next: Cell::new(start.add(mem::size_of::<Header>())),
                end: Cell::new(start.add(size)),
                more: Cell::new(ptr::null_mut()),
                first_size: size,
                last_size: Cell::new(size),
                bytes: Cell::new(size),
            });
        }
        Arena { header }
    }

    #[inline(always)]
    fn header(&self) -> &Header {
        // SAFETY: the header stays valid while any clone of the arena is
        // alive (it is given back when the count reaches zero), and is only
        // reached through shared references (its fields are `Cell`s).
        unsafe { self.header.as_ref() }
    }

    /// Bytes of memory the arena holds: every block it took, used or not,
    /// its own bookkeeping included. What a request cost in memory.
    pub fn allocated_bytes(&self) -> usize {
        self.header().bytes.get()
    }

    /// `layout` from the current block, if it fits.
    #[inline(always)]
    fn bump(&self, layout: Layout) -> Option<NonNull<u8>> {
        let h = self.header();
        let next = h.next.get();
        // The bytes up to the next multiple of the (power of two) alignment.
        let pad = next.addr().wrapping_neg() & (layout.align() - 1);
        let room = h.end.get().addr() - next.addr();
        if pad > room || layout.size() > room - pad {
            return None;
        }
        // SAFETY: `pad + size <= room`, so the block's free space holds the
        // padding and the allocation, and both pointers stay in the block
        // (or one past its end).
        unsafe {
            let start = next.add(pad);
            h.next.set(start.add(layout.size()));
            Some(NonNull::new_unchecked(start))
        }
    }

    /// `layout` from a new block: the current one is full.
    #[cold]
    #[inline(never)]
    fn bump_new_block(&self, layout: Layout) -> Result<NonNull<u8>, AllocError> {
        let h = self.header();
        let header_size = mem::size_of::<Link>();
        let needed = layout
            .size()
            .checked_add(layout.align().max(BLOCK_ALIGN))
            .and_then(|n| n.checked_add(header_size))
            .ok_or(AllocError)?;
        let doubled = h.last_size.get().saturating_mul(2).min(LARGEST);
        let size = if needed > doubled {
            needed
                .checked_next_power_of_two()
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or(AllocError)?
        } else {
            doubled
        };
        let block = take_block(size);
        let link = block.cast::<Link>();
        // SAFETY: `block` is valid for `size` bytes, aligned to
        // `BLOCK_ALIGN` (enough for a `Link`), and `size` is at least
        // `header_size` plus the allocation plus its worst-case padding, so
        // the free space after the link holds the allocation.
        unsafe {
            link.as_ptr().write(Link {
                next: h.more.get(),
                size,
            });
            h.more.set(link.as_ptr());
            h.next.set(block.as_ptr().add(header_size));
            h.end.set(block.as_ptr().add(size));
        }
        h.last_size.set(size);
        h.bytes.set(h.bytes.get() + size);
        self.bump(layout).ok_or(AllocError)
    }

    /// Whether `ptr..ptr + size` is the most recent allocation of the
    /// current block, so that it can grow, shrink or be freed in place.
    #[inline(always)]
    fn is_last(&self, ptr: NonNull<u8>, size: usize) -> bool {
        // An allocation in an earlier block cannot end where the current free
        // space starts: every block begins with a header, so the free space
        // of the current block starts after it.
        ptr.as_ptr() as usize + size == self.header().next.get() as usize
    }
}

impl Default for Arena {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Arena {
    #[inline]
    fn clone(&self) -> Self {
        let refs = &self.header().refs;
        refs.set(refs.get() + 1);
        Arena {
            header: self.header,
        }
    }
}

impl Drop for Arena {
    #[inline]
    fn drop(&mut self) {
        let refs = &self.header().refs;
        let left = refs.get() - 1;
        refs.set(left);
        if left == 0 {
            // SAFETY: this was the last clone: nothing can reach the memory
            // any more (every collection in the arena holds a clone).
            unsafe { give_back(self.header) };
        }
    }
}

/// Gives every block of the arena whose header is `header` back.
///
/// # Safety
///
/// No clone of the arena is alive.
#[cold]
#[inline(never)]
unsafe fn give_back(header: NonNull<Header>) {
    // SAFETY: the header is valid until its block is given back, last.
    let (mut link, first_size) = unsafe {
        let h = header.as_ref();
        (h.more.get(), h.first_size)
    };
    while let Some(block) = NonNull::new(link) {
        // SAFETY: every link was written by `bump_new_block` at the start of
        // a block of `size` bytes, which nothing uses any more.
        let size = unsafe {
            let l = block.as_ref();
            link = l.next;
            l.size
        };
        give_block(block.cast(), size);
    }
    if first_size == FIRST {
        give_first(header.cast());
    } else {
        give_block(header.cast(), first_size);
    }
}

/// Most free first blocks (of [`FIRST`] bytes) a thread keeps: 256 KiB.
const KEEP_FIRSTS: usize = 64;

/// A free first block, linked to the next through its own memory.
struct FreeBlock {
    next: *mut FreeBlock,
}

/// This thread's free first blocks: every arena takes one, so they get a
/// list of their own, popped and pushed without a search.
struct Firsts {
    head: Cell<*mut FreeBlock>,
    count: Cell<usize>,
}

impl Drop for Firsts {
    fn drop(&mut self) {
        let mut block = self.head.get();
        while !block.is_null() {
            // SAFETY: every block in the list is a free block of `FIRST`
            // bytes from the global allocator, whose first word links it to
            // the next.
            unsafe {
                let next = (*block).next;
                std::alloc::dealloc(block.cast(), block_layout(FIRST));
                block = next;
            }
        }
    }
}

thread_local! {
    static FIRSTS: Firsts = const {
        Firsts { head: Cell::new(ptr::null_mut()), count: Cell::new(0) }
    };
}

/// A first block, from this thread's list when it has one.
#[inline]
fn take_first() -> NonNull<u8> {
    let reused = FIRSTS
        .try_with(|f| {
            let block = NonNull::new(f.head.get())?;
            // SAFETY: a block in the list is free and starts with its link.
            f.head.set(unsafe { block.as_ref().next });
            f.count.set(f.count.get() - 1);
            Some(block.cast())
        })
        .ok()
        .flatten();
    match reused {
        Some(block) => block,
        None => new_block(FIRST),
    }
}

/// Gives a first block back to this thread's list, or to the allocator when
/// the list is full or the thread is being torn down.
#[inline]
fn give_first(block: NonNull<u8>) {
    let kept = FIRSTS
        .try_with(|f| {
            if f.count.get() >= KEEP_FIRSTS {
                return false;
            }
            let free = block.cast::<FreeBlock>();
            // SAFETY: nothing uses the block any more; it is `FIRST` bytes,
            // aligned for a pointer.
            unsafe { free.as_ptr().write(FreeBlock { next: f.head.get() }) };
            f.head.set(free.as_ptr());
            f.count.set(f.count.get() + 1);
            true
        })
        .unwrap_or(false);
    if !kept {
        // SAFETY: allocated by `new_block` with this layout.
        unsafe { std::alloc::dealloc(block.as_ptr(), block_layout(FIRST)) };
    }
}

/// A block of `size` bytes from the global allocator.
#[cold]
#[inline(never)]
fn new_block(size: usize) -> NonNull<u8> {
    let layout = block_layout(size);
    // SAFETY: the size is not zero.
    NonNull::new(unsafe { std::alloc::alloc(layout) })
        .unwrap_or_else(|| std::alloc::handle_alloc_error(layout))
}

fn block_layout(size: usize) -> Layout {
    Layout::from_size_align(size, BLOCK_ALIGN).expect("a block size below isize::MAX")
}

/// A block of `size` bytes, from this thread's cache of free blocks when one
/// of that size is there.
fn take_block(size: usize) -> NonNull<u8> {
    taskbox::take(block_layout(size))
}

/// Gives a block from [`take_block`] back to this thread's cache (or to the
/// allocator, when the cache is full).
fn give_block(block: NonNull<u8>, size: usize) {
    taskbox::give(block, block_layout(size));
}

// SAFETY: a block handed out stays valid, and is never handed out again,
// until it is freed or the arena and all its clones are dropped (the memory
// goes back only when the count of clones reaches zero). A clone is the same
// allocator: it shares the header. `allocate` returns memory of the asked
// size and alignment; `grow` and `shrink` keep the contents.
unsafe impl Allocator for Arena {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = match self.bump(layout) {
            Some(ptr) => ptr,
            None => self.bump_new_block(layout)?,
        };
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // The last allocation's room is reused; any other waits for the
        // arena to go.
        if self.is_last(ptr, layout.size()) {
            self.header().next.set(ptr.as_ptr());
        }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let h = self.header();
        if self.is_last(ptr, old.size())
            && ptr.as_ptr().align_offset(new.align()) == 0
            && new.size() <= h.end.get() as usize - ptr.as_ptr() as usize
        {
            // SAFETY: the allocation is the last of the current block and the
            // block has room for its new size after it.
            h.next.set(unsafe { ptr.as_ptr().add(new.size()) });
            return Ok(NonNull::slice_from_raw_parts(ptr, new.size()));
        }
        let to = self.allocate(new)?;
        // SAFETY: the caller guarantees `ptr` is an allocation of `old` (so
        // valid for `old.size()` reads) and `new.size() >= old.size()`; `to`
        // is a different allocation, valid for `new.size()` writes.
        unsafe {
            ptr::copy_nonoverlapping(ptr.as_ptr(), to.cast::<u8>().as_ptr(), old.size());
            self.deallocate(ptr, old);
        }
        Ok(to)
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if ptr.as_ptr().align_offset(new.align()) == 0 {
            if self.is_last(ptr, old.size()) {
                // SAFETY: `new.size() <= old.size()`: still inside the
                // allocation.
                self.header()
                    .next
                    .set(unsafe { ptr.as_ptr().add(new.size()) });
            }
            return Ok(NonNull::slice_from_raw_parts(ptr, new.size()));
        }
        let to = self.allocate(new)?;
        // SAFETY: `ptr` is valid for `old.size() >= new.size()` reads, `to`
        // is a different allocation valid for `new.size()` writes.
        unsafe {
            ptr::copy_nonoverlapping(ptr.as_ptr(), to.cast::<u8>().as_ptr(), new.size());
            self.deallocate(ptr, old);
        }
        Ok(to)
    }
}

// A panic cannot leave an arena half-updated: every change to the header
// is a few plain stores with nothing between them that can panic, and the
// only calls that can (a block size check, the global allocator) come before
// the first store. So an arena seen again after a caught panic is whole,
// as a `Vec` would be, and the types that hold one keep these traits.
impl std::panic::UnwindSafe for Arena {}
impl std::panic::RefUnwindSafe for Arena {}

impl fmt::Debug for Arena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = self.header();
        f.debug_struct("Arena")
            .field("allocated_bytes", &h.bytes.get())
            .field("clones", &h.refs.get())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vec_grows_in_place_while_it_is_the_last_allocation() {
        let arena = Arena::new();
        let mut v: Vec<u8, Arena> = Vec::with_capacity_in(16, arena.clone());
        let first = v.as_ptr();
        v.extend_from_slice(&[7; 16]);
        v.extend_from_slice(&[8; 1000]);
        assert_eq!(v.as_ptr(), first, "grew where it was");
        assert_eq!(arena.allocated_bytes(), FIRST, "no second block");
        assert_eq!(&v[..16], &[7; 16]);
        assert!(v[16..].iter().all(|&b| b == 8));
    }

    #[test]
    fn a_vec_that_is_not_last_is_copied_when_it_grows() {
        let arena = Arena::new();
        let mut a: Vec<u32, Arena> = Vec::with_capacity_in(4, arena.clone());
        let b: Vec<u64, Arena> = Vec::with_capacity_in(4, arena.clone());
        a.extend([1, 2, 3, 4]);
        let before = a.as_ptr();
        a.push(5);
        assert_ne!(a.as_ptr(), before, "moved past `b`");
        assert_eq!(a, [1, 2, 3, 4, 5]);
        assert_eq!(b.capacity(), 4);
    }

    #[test]
    fn alignment_is_kept() {
        #[repr(align(64))]
        struct Wide(#[allow(dead_code)] u8);
        let arena = Arena::new();
        let _byte = Box::new_in(1u8, arena.clone());
        for _ in 0..100 {
            let wide = Box::new_in(Wide(1), arena.clone());
            assert_eq!(&*wide as *const Wide as usize % 64, 0);
            let _odd = Box::new_in([0u8; 3], arena.clone());
        }
    }

    #[test]
    fn it_grows_by_blocks_and_gives_them_all_back() {
        let arena = Arena::new();
        let mut keep = Vec::new();
        for i in 0..300u32 {
            let mut b: Vec<u32, Arena> = Vec::with_capacity_in(16, arena.clone());
            b.extend(i..i + 16);
            keep.push(b);
        }
        // 300 x 64 bytes, in blocks that double from 4 KiB.
        assert!(arena.allocated_bytes() >= 300 * 64);
        assert!(arena.allocated_bytes() <= 4 * 300 * 64);
        for (i, b) in keep.iter().enumerate() {
            assert_eq!(b[0], i as u32);
            assert_eq!(b[15], i as u32 + 15);
        }
        drop(arena);
        // The vectors hold clones: the memory is still theirs.
        assert_eq!(keep[299][15], 299 + 15);
        drop(keep);
    }

    #[test]
    fn a_large_allocation_gets_a_block_of_its_own() {
        let arena = Arena::new();
        let mut big: Vec<u8, Arena> = Vec::with_capacity_in(3 << 20, arena.clone());
        big.push(1);
        assert!(big.capacity() >= 3 << 20);
        assert!(arena.allocated_bytes() >= FIRST + (3 << 20));
        let small = Box::new_in(5u64, arena.clone());
        assert_eq!(*small, 5);
        assert_eq!(big[0], 1);
    }

    #[test]
    fn with_capacity_takes_one_block_for_the_whole_request() {
        let arena = Arena::with_capacity(20_000);
        assert_eq!(arena.allocated_bytes(), 32 * 1024);
        let mut v: Vec<u8, Arena> = Vec::new_in(arena.clone());
        v.resize(20_000, 0);
        assert_eq!(arena.allocated_bytes(), 32 * 1024);
        assert_eq!(Arena::with_capacity(usize::MAX).allocated_bytes(), LARGEST);
        assert_eq!(Arena::with_capacity(0).allocated_bytes(), FIRST);
    }

    #[test]
    fn the_last_allocation_freed_is_reused() {
        let arena = Arena::new();
        let a = Box::new_in([0u8; 100], arena.clone());
        let at = &*a as *const [u8; 100] as usize;
        drop(a);
        let b = Box::new_in([1u8; 100], arena.clone());
        assert_eq!(&*b as *const [u8; 100] as usize, at);
    }

    #[test]
    fn shrink_keeps_the_contents() {
        let arena = Arena::new();
        let mut v: Vec<u16, Arena> = Vec::with_capacity_in(100, arena.clone());
        v.extend(0..10);
        v.shrink_to_fit();
        assert_eq!(v.capacity(), 10);
        assert_eq!(v, (0..10).collect::<Vec<_>>());
        // Freed room after it is reused.
        let w: Vec<u16, Arena> = Vec::with_capacity_in(4, arena.clone());
        assert_eq!(w.as_ptr() as usize, v.as_ptr() as usize + 20);
    }

    #[test]
    fn zero_sized_allocations() {
        let arena = Arena::new();
        let v: Vec<(), Arena> = Vec::with_capacity_in(10, arena.clone());
        assert_eq!(v.capacity(), usize::MAX);
        let e: Box<[u8], Arena> = Vec::new_in(arena.clone()).into_boxed_slice();
        assert!(e.is_empty());
        let z = Box::new_in((), arena.clone());
        drop(z);
        assert_eq!(arena.allocated_bytes(), FIRST);
    }

    #[test]
    fn debug_names_its_size() {
        let arena = Arena::new();
        let s = format!("{arena:?}");
        assert!(s.contains("allocated_bytes: 4096"), "{s}");
    }
}
