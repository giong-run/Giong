//! Read buffers of large requests, kept for the next upload.
//!
//! The server gives the read buffer of a large request back to the
//! allocator as soon as the request is done, so that an idle worker holds
//! none. But an allocator may hand blocks of this size straight to the
//! kernel, and the next upload then pays for each of their pages again: a
//! page fault and a page of zeros, for memory that the body is about to
//! overwrite. Windows' heap always does, which was nine tenths of the
//! server's CPU time for uploads of 1 MiB. glibc does whenever the top of
//! its heap is free for more than twice the size of such a buffer: with the
//! uploads of 16 connections at once on io_uring, about each time, which was
//! more than half of the time. So there a worker keeps the buffers while
//! uploads follow one another. Every [`IDLE`] it gives back those that no
//! upload needed since the last time, all of them once uploads have stopped,
//! or as soon as memory runs short. macOS' allocator keeps such blocks
//! itself.

use std::cell::RefCell;
use std::time::Duration;

use giong::observe::MemoryStage;

use crate::{memlimit, memory};

/// Whether this system's buffers are kept.
const ENABLED: bool = cfg!(any(windows, target_os = "linux"));

/// How long a buffer that no upload needs is kept.
const IDLE: Duration = Duration::from_secs(1);

/// Most bytes one worker keeps: the bodies of a few large uploads at once.
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// The largest buffer kept: a body longer than this is not received again
/// soon enough for its page faults to matter.
const MAX_BUFFER: usize = 8 * 1024 * 1024 + 64 * 1024;

/// The smallest buffer kept, larger than those that small requests and the
/// first piece of a large one leave: no large body fits them, and they would
/// only fill the list.
const MIN_BUFFER: usize = 64 * 1024 + 1;

/// Most buffers one worker keeps: [`take`] may look at each.
const MAX_BUFFERS: usize = 64;

struct Kept {
    buffers: Vec<Vec<u8>>,
    /// Capacity of all of `buffers`.
    bytes: usize,
    /// The least `bytes` was since the keeper last looked: what no upload
    /// needed.
    spare: usize,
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
            spare: 0,
            used: false,
            keeper: false,
        })
    };
}

/// Makes room in `buf`, which is full, for a large body: `more` bytes of the
/// `whole` rest of it. What it held moves to a kept buffer if one fits, best
/// one with room for the whole body, and the old one is returned.
#[cold]
#[inline(never)]
pub(crate) fn grow(buf: &mut Vec<u8>, more: usize, whole: usize) -> Option<Vec<u8>> {
    // The last few bytes of a body are not worth copying what came before.
    if ENABLED && whole >= buf.len() {
        if let Some(mut kept) =
            take(buf.len() + whole).or_else(|| (more < whole).then(|| take(buf.len() + more))?)
        {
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
        let buf = kept.buffers.remove(at);
        kept.bytes -= buf.capacity();
        kept.spare = kept.spare.min(kept.bytes);
        Some(buf)
    })
}

/// Keeps `buf`, which is empty, if uploads are under way and there is room;
/// it is freed if not. When memory runs short, the others go with it.
#[cold]
#[inline(never)]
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
        let fits = (MIN_BUFFER..=MAX_BUFFER).contains(&capacity)
            && kept.buffers.len() < MAX_BUFFERS
            && kept.bytes + capacity <= MAX_BYTES;
        if kept.keeper && fits {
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
        kept.spare = 0;
        kept.buffers = Vec::new();
    });
}

/// Frees the buffers that no upload needed since the last call: those at the
/// front, since [`take`] looks from the back. `true` if there were any.
fn let_spare_go() -> bool {
    KEPT.with(|kept| {
        let kept = &mut *kept.borrow_mut();
        let mut spare = kept.spare;
        let unused = |b: &&Vec<u8>| {
            let fits = b.capacity() <= spare;
            spare -= if fits { b.capacity() } else { 0 };
            fits
        };
        let n = kept.buffers.iter().take_while(unused).count();
        kept.bytes -= kept.buffers.drain(..n).map(|b| b.capacity()).sum::<usize>();
        kept.spare = kept.bytes;
        n > 0
    })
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

async fn keeper(kept: Keeper) {
    loop {
        giong::time::sleep(IDLE).await;
        if !KEPT.with(|kept| std::mem::replace(&mut kept.borrow_mut().used, false)) {
            break;
        }
        if memory_is_short() {
            let_go();
        } else if !let_spare_go() {
            continue;
        }
        // glibc's heap would keep the pages: the buffers lie between blocks
        // that live longer.
        giong::release_free_memory();
    }
    drop(kept);
    giong::release_free_memory();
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
            assert!(tenant
                .enter(async { grow(&mut buf, MIB, MIB) })
                .await
                .is_none());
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
            let old = grow(&mut next, MIB, MIB).expect("the kept buffer");
            assert_eq!((&old[..], &next[..]), (&b"next"[..], &b"next"[..]));
            assert_eq!(next.capacity(), capacity);
            assert_eq!(kept(), (0, 0));

            // Bounded.
            for _ in 0..40 {
                give(Vec::with_capacity(MIB));
            }
            give(Vec::with_capacity(MAX_BUFFER + 1));
            give(Vec::with_capacity(MIN_BUFFER - 1));
            assert_eq!(kept(), (32, 32 * MIB));

            let_go();
            for _ in 0..100 {
                give(Vec::with_capacity(MIN_BUFFER));
            }
            assert_eq!(kept().0, MAX_BUFFERS);

            // Not near the runtime's memory limit.
            memlimit::FORCED.with(|stage| stage.set(Some(MemoryStage::Pause)));
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (0, 0));
            memlimit::FORCED.with(|stage| stage.set(None));
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (1, MIB));

            // Room for the whole body before room for the next part of it.
            give(Vec::with_capacity(4 * MIB));
            give(Vec::with_capacity(MIB));
            let mut long = Vec::new();
            grow(&mut long, MIB, 4 * MIB).expect("a kept buffer");
            assert_eq!(long.capacity(), 4 * MIB);
            long = Vec::new();
            grow(&mut long, MIB, 3 * MIB + MIB / 2).expect("a kept buffer");
            assert_eq!(long.capacity(), MIB);
            give(long);
            assert_eq!(kept(), (2, 2 * MIB));

            // One upload at a time goes on: the buffer it needs stays, the
            // other does not.
            for _ in 0..5 {
                giong::time::sleep(IDLE / 2).await;
                let buf = take(MIB).expect("the buffer in use");
                giong::time::sleep(IDLE / 50).await;
                give(buf);
            }
            assert_eq!(kept(), (1, MIB));

            // None any more.
            giong::time::sleep(IDLE * 5 / 2).await;
            assert_eq!(kept(), (0, 0));
            give(Vec::with_capacity(MIB));
            assert_eq!(kept(), (0, 0));
        });
    }
}
