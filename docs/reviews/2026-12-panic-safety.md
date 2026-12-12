# Panic safety of the unsafe core

| | |
|---|---|
| Date | 2026-12-12 |
| Code | `main` at 1.6.19 (`1d5bbea`) |
| Question | The three classes of unsoundness that surveys of unsafe Rust keep finding in async runtimes and collections: unsafe code that breaks an invariant and then calls code that may panic; unsafe code that trusts a trait someone else implements; state that belongs to the whole process (exit, exec, thread-local destructors, signals) |
| Method | Reading the code and its tests, file by file. No tool was run for this review; Miri, the sanitizers, Kani and Verus run in CI as before |
| Result | No memory-safety finding. One contract written down (`Slab::fill_vacant`), one theoretical note |

The runtime holds values it did not write: futures, their outputs, wakers, closures. Any of
them may panic in `poll`, in `drop`, in `clone` or in `wake`. The question for every unsafe
block near one of those calls is what state the runtime is in while the call runs, and what
it finds if the call unwinds.

## What was read

| File | What it holds of the user's | What a panic in it meets |
|---|---|---|
| `src/taskbox.rs` | the task's future and output, in a block from the worker's cache | a guard gives the block back when the value's drop unwinds (`gives_the_block_back_when_the_value_panics_in_drop`); the cache is borrowed only around its own pushes and pops, never across a user call |
| `src/executor.rs` | `poll` and `drop` of every task, the join slot | both run inside `catch_unwind`; a panic in the future's drop is the task's panic and the handle still learns the result; the waker handed to `poll` is borrowed (`ManuallyDrop`), so no reference count is owed on unwind |
| `src/sync/oneshot.rs` | the receiver's waker, the value | the state bits are cleared before the waker is dropped or cloned; a panicking waker leaks the shared block and breaks nothing |
| `src/sync.rs`, `src/sync/wait.rs`, `notify`, `semaphore`, `mutex`, `rwlock`, `broadcast` | wakers of waiting tasks | wakers are collected and woken after the lock is released; the copied waker in the channels is used for `will_wake` only |
| `src/task/scope.rs` | children that borrow local data | the unsafe code is pin projection; children are stored in the scope and dropped with it, panic or not |
| `src/slab.rs` | task slots | see below |
| `src/buf.rs` | buffers passed to the kernel | `IoBuf` and `IoBufMut` are `unsafe trait`s: whoever implements them promises a stable pointer, and the runtime's own implementations are for concrete types |
| `src/kbox.rs`, `src/driver/uring.rs` (operation lifecycle) | buffers and futures of operations in flight | an operation whose future is dropped keeps its resources until the kernel is done (`Lifecycle::Ignored`); values with a user's `Drop` are dropped later, outside the completion loop; Kani proves the lifecycle |
| `src/budget.rs`, `src/grant.rs`, `src/observe/requests.rs` | nothing; raw pointers in thread-locals around a poll | a guard restores the previous pointer on unwind |
| `src/arena.rs` | values allocated in an arena | no user call while an invariant is open |
| `src/process/sys.rs`, `src/sys/unix.rs`, `src/signal.rs` | process-wide state | no `fork` of its own (std's `Command`, a pidfd for the wait); signal handlers do async-signal-safe work only and save `errno`; the descriptor a handler writes to is never closed, so it cannot be reused under the handler |
| thread-locals read on teardown paths | | `try_with`, so a destructor that runs after the runtime's own does not abort |

## Notes

1. **`Slab::fill_vacant` takes the slot off the free list before it calls `make`.** If
   `make` panicked, the slot would stay vacant and off the list, and `len` would be one too
   high: a leaked slot and a wrong count, not unsoundness (the slot still reads as vacant).
   Its one caller, the spawn path, passes a struct literal of values it already holds, which
   cannot panic. The function now says so in its documentation. Reordering it was not
   done: it is on the spawn path, and there is nothing to fix for the caller it has.
2. **`taskbox::with_cache` hands out `&mut Cache` from an `UnsafeCell`.** It would alias
   only if code run inside it called back into the cache: the allocator is the only such
   code, so a `#[global_allocator]` that spawns giong tasks from inside `alloc` would. No
   allocator does; noted so the next reader does not have to rediscover it.

## Not read in this review

The other crates' unsafe code (giong-http, giong-tls, giong-quic, giong-flate), `src/ipc.rs`
(covered by Verus against any peer, not for panics), `src/record/session.rs`, the sandbox,
`src/net/`, the IOCP driver and the `sys` layers' FFI beyond the files above.
