//! Where a result's rows are allocated: [`Store`], the global allocator or,
//! with the `allocator-api` feature, a `giong::arena::Arena`.
//!
//! Everything that needs Rust 1.100 (the stable `Allocator` trait) is here,
//! so that Clippy checks only this module against that version (see
//! `lib.rs`); the rest of the crate keeps its minimum Rust.

/// Where a result's buffers are allocated: the global allocator, or, with
/// the `allocator-api` feature, the arena given to
/// [`Client::query_in`](crate::Client::query_in).
#[cfg(feature = "allocator-api")]
#[derive(Clone)]
pub(crate) struct Store(Option<giong::arena::Arena>);

/// Where a result's buffers are allocated: the global allocator (built
/// without the `allocator-api` feature, the only choice).
#[cfg(not(feature = "allocator-api"))]
#[derive(Clone, Copy)]
pub(crate) struct Store;

/// A vector in a [`Store`].
#[cfg(feature = "allocator-api")]
pub(crate) type Buf<T> = Vec<T, Store>;
/// A vector in a [`Store`].
#[cfg(not(feature = "allocator-api"))]
pub(crate) type Buf<T> = Vec<T>;

impl Store {
    /// The global allocator.
    #[inline]
    pub(crate) fn global() -> Self {
        #[cfg(feature = "allocator-api")]
        return Store(None);
        #[cfg(not(feature = "allocator-api"))]
        return Store;
    }

    /// The arena's store.
    #[cfg(feature = "allocator-api")]
    pub(crate) fn arena(arena: &giong::arena::Arena) -> Self {
        Store(Some(arena.clone()))
    }

    /// Whether this is an arena rather than the global allocator.
    #[cfg(feature = "allocator-api")]
    pub(crate) fn is_arena(&self) -> bool {
        self.0.is_some()
    }

    /// The store `buf` is allocated in.
    #[inline]
    pub(crate) fn of<T>(buf: &Buf<T>) -> Self {
        #[cfg(feature = "allocator-api")]
        return buf.allocator().clone();
        #[cfg(not(feature = "allocator-api"))]
        {
            let _ = buf;
            Store
        }
    }

    /// An empty vector in this store.
    #[inline]
    pub(crate) fn vec<T>(&self) -> Buf<T> {
        #[cfg(feature = "allocator-api")]
        return Vec::new_in(self.clone());
        #[cfg(not(feature = "allocator-api"))]
        return Vec::new();
    }
}

// SAFETY: forwards every call to the global allocator or to the arena,
// chosen when the store was made and never changed, so a block is always
// freed, grown or shrunk by the allocator that made it; both uphold the
// trait's contract themselves.
#[cfg(feature = "allocator-api")]
unsafe impl std::alloc::Allocator for Store {
    #[inline]
    fn allocate(
        &self,
        layout: std::alloc::Layout,
    ) -> Result<std::ptr::NonNull<[u8]>, std::alloc::AllocError> {
        match &self.0 {
            Some(arena) => arena.allocate(layout),
            None => std::alloc::Global.allocate(layout),
        }
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: std::ptr::NonNull<u8>, layout: std::alloc::Layout) {
        // SAFETY: the caller's guarantees, passed on to the allocator that
        // made the block.
        unsafe {
            match &self.0 {
                Some(arena) => arena.deallocate(ptr, layout),
                None => std::alloc::Global.deallocate(ptr, layout),
            }
        }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: std::ptr::NonNull<u8>,
        old: std::alloc::Layout,
        new: std::alloc::Layout,
    ) -> Result<std::ptr::NonNull<[u8]>, std::alloc::AllocError> {
        // SAFETY: as in `deallocate`.
        unsafe {
            match &self.0 {
                Some(arena) => arena.grow(ptr, old, new),
                None => std::alloc::Global.grow(ptr, old, new),
            }
        }
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: std::ptr::NonNull<u8>,
        old: std::alloc::Layout,
        new: std::alloc::Layout,
    ) -> Result<std::ptr::NonNull<[u8]>, std::alloc::AllocError> {
        // SAFETY: as in `deallocate`.
        unsafe {
            match &self.0 {
                Some(arena) => arena.shrink(ptr, old, new),
                None => std::alloc::Global.shrink(ptr, old, new),
            }
        }
    }
}

/// `items`, `count` of them, in a vector in `arena`.
#[cfg(feature = "allocator-api")]
pub(crate) fn list_in<T>(
    arena: &giong::arena::Arena,
    count: usize,
    items: impl Iterator<Item = T>,
) -> Vec<T, giong::arena::Arena> {
    let mut list = Vec::with_capacity_in(count, arena.clone());
    list.extend(items);
    list
}
