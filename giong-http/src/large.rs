//! Read buffers of large requests, kept for the next upload.
//!
//! The server gives the read buffer of a large request back to the
//! allocator as soon as the request is done, so that an idle worker holds
//! none. Windows' heap hands blocks of this size straight to the kernel,
//! and the next upload pays for each of their pages again: a page fault and
//! a page of zeros, for memory that the body is about to overwrite. That
//! was nine tenths of the server's CPU time for uploads of 1 MiB. So there
//! a worker keeps the buffers while uploads follow one another, and gives
//! them back [`IDLE`] after the last, or as soon as memory runs short. Other
//! systems' allocators keep such blocks themselves.

use std::cell::RefCell;
use std::time::Duration;

use giong::observe::MemoryStage;

use crate::{memlimit, memory};

/// Whether this system's buffers are kept.
const ENABLED: bool = cfg!(windows);

/// How long after the last upload the buffers go.
const IDLE: Duration = Duration::from_secs(1);

/// Most bytes one worker keeps.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// The largest buffer kept: one that a longer body grew again would only
/// push the others out.
const MAX_BUFFER: usize = 2 * 1024 * 1024;

struct Kept {
    buffers: Vec<Vec<u8>>,
    /// Capacity of all of `buffers`.
    bytes: usize,
    /// A large body came since the keeper last looked.
    used: bool,
    /// The task that lets the buffers go is running.
    keeper: bool,
}

thread_local! {
    static KEPT: RefCell<Kept> = const {
        RefCell::new(Kept {
            buffers: Vec::new(),
            bytes: 0,
            used: false,
            keeper: false,
        })
    };
}

/// Makes room in `buf`, which is full, for a large body: `more` bytes. What
/// it held moves to a kept buffer if one fits, and the old one is returned.
pub(crate) fn grow(buf: &mut Vec<u8>, more: usize) -> Option<Vec<u8>> {
    if ENABLED {
        if let Some(mut kept) = take(buf.len() + more) {
            kept.extend_from_slice(buf);
            return Some(std::mem::replace(buf, kept));
        }
    }
    buf.reserve_exact(more);
    None
}

/// An empty buffer with room for `room` bytes, and not for more than twice
/// that: a handler may hold it for long.
fn take(room: usize) -> Option<Vec<u8>> {
    let start = KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.used = true;
        !std::mem::replace(&mut kept.keeper, true)
    });
    if start {
        // For every upload of the worker: outside the budget of the first.
        drop(giong::budget::outside(|| giong::spawn(keeper(Keeper))));
        return None;
    }
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        let fits = |b: &Vec<u8>| b.capacity() >= room && b.capacity() / 2 <= room;
        let at = kept.buffers.iter().rposition(fits)?;
        let buf = kept.buffers.swap_remove(at);
        kept.bytes -= buf.capacity();
        Some(buf)
    })
}

/// Keeps `buf`, which is empty, if uploads are under way and there is room;
/// it is freed if not. When memory runs short, the others go with it.
pub(crate) fn give(buf: Vec<u8>) {
    if !ENABLED {
        return;
    }
    if memory_is_short() {
        return let_go();
    }
    // Not while the thread ends.
    let _ = KEPT.try_with(|kept| {
        let mut kept = kept.borrow_mut();
        let capacity = buf.capacity();
        if kept.keeper && capacity <= MAX_BUFFER && kept.bytes + capacity <= MAX_BYTES {
            kept.bytes += capacity;
            kept.buffers.push(buf);
        }
    });
}

/// The runtime's memory limit is near, or the process or the machine has
/// little left.
fn memory_is_short() -> bool {
    memlimit::stage() != MemoryStage::Normal || memory::low(memory::AUTO)
}

/// Frees what is kept.
fn let_go() {
    let _ = KEPT.try_with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.bytes = 0;
        kept.buffers = Vec::new();
    });
}

/// Lets the buffers go when it is dropped: the uploads have stopped, or
/// the worker ends.
struct Keeper;

impl Drop for Keeper {
    fn drop(&mut self) {
        let _ = KEPT.try_with(|kept| kept.borrow_mut().keeper = false);
        let_go();
    }
}

async fn keeper(_kept: Keeper) {
    loop {
        giong::time::sleep(IDLE).await;
        if !KEPT.with(|kept| std::mem::replace(&mut kept.borrow_mut().used, false)) {
            return;
        }
        if memory_is_short() {
            let_go();
        }
    }
}

#[cfg(test)]
mod tests {
    use giong::budget::{Budget, Limits};

    use super::*;

    fn kept() -> (usize, usize) {
        KEPT.with(|kept| {
            let kept = kept.borrow();
            let bytes = kept.buffers.iter().map(Vec::capacity).sum();
            assert_eq!(kept.bytes, bytes);
            (kept.buffers.len(), bytes)
        })
    }

    #[test]
    fn buffers_are_kept_while_uploads_follow_and_go_after_them() {
        const MIB: usize = 1024 * 1024;
        giong::block_on(async {
            // Nobody uploads: nothing is kept.
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (0, 0));

            let tenant = Budget::new("tenant", Limits::new().tasks(1));
            let mut buf = b"head".to_vec();
            buf.shrink_to_fit();
            assert!(tenant.enter(async { grow(&mut buf, MIB) }).await.is_none());
            assert_eq!(tenant.stats().tasks.used, 0, "the keeper is nobody's");
            assert_eq!(buf, b"head");
            assert!(buf.capacity() >= MIB + 4);
            let capacity = buf.capacity();
            buf.clear();
            give(buf);
            assert_eq!(kept(), if ENABLED { (1, capacity) } else { (0, 0) });
            if !ENABLED {
                return;
            }

            // Not for a request that needs much less, or more.
            assert!(take(MIB / 4).is_none());
            assert!(take(2 * MIB).is_none());
            let mut next = b"next".to_vec();
            let old = grow(&mut next, MIB).expect("the kept buffer");
            assert_eq!((&old[..], &next[..]), (&b"next"[..], &b"next"[..]));
            assert_eq!(next.capacity(), capacity);
            assert_eq!(kept(), (0, 0));

            // Bounded.
            for _ in 0..20 {
                give(Vec::with_capacity(MIB));
            }
            give(Vec::with_capacity(MAX_BUFFER + 1));
            assert_eq!(kept(), (8, 8 * MIB));

            // Not near the runtime's memory limit.
            memlimit::FORCED.with(|stage| stage.set(Some(MemoryStage::Pause)));
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (0, 0));
            memlimit::FORCED.with(|stage| stage.set(None));
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (1, MIB));

            giong::time::sleep(IDLE * 5 / 2).await;
            assert_eq!(kept(), (0, 0));
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (0, 0));
        });
    }
}
