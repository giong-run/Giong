# Verus proofs

[Kani](kani.md) proves the unsafe core for every input within stated bounds (5 slots, 2
buffers), and loom checks the wake-up handshakes for two or three threads. [Verus](https://github.com/verus-lang/verus) proves properties for *every* input
with no bound at all: it turns the code and its specification into formulas that an SMT
solver (Z3) checks once for all values. The proofs live in `verify/`, outside every crate:
no user of giong compiles them, downloads Verus or gets a new dependency, and the code
they prove is the code that ships, unchanged (0 instructions of difference).

```sh
python3 scripts/verus.py install   # the pinned Verus and Vest into target/verus, and Rust 1.100.0
python3 scripts/verus.py all       # drift, prove, planted (about a minute; the first run
                                   # verifies vest_lib too, about 2 minutes more)
scripts/check.sh verus             # the same
```

CI: the `lint` job runs `scripts/verus.py drift` on every pull request (Python only, under a
second); the `verus` job installs Verus and runs `all` in the merge queue, and on a pull
request that changes `verify/` or `scripts/verus.py`. The three proofs take 10 seconds, the
sixteen planted bugs about 60 more; `vest_lib` is verified once per pinned version (about
2 minutes) and then restored from the cache; the rest of the job's minutes are the runner's
setup.

## What is proven

| Proof | Property | Bounds | Time |
| --- | --- | --- | --- |
| `verify/wakeups.rs` | **A worker never forgets a task.** In every execution in which the worker and each waking thread get to run (weak fairness), every wake-up of a live task is followed by a poll of that task that sees it, unless the task finishes first. The model has `RunFlag` (`try_enqueue`, the worker-only half `try_enqueue_here` sets on the worker's own thread, `begin_poll`), `Doorbell` (`ring`, `take` with its load before the swap, `prepare_park`, `unpark`), the injector, the run queue and its batches, the eventfd and the worker's sleep, with spawns, wake-ups from the worker's own thread and spurious returns from the kernel allowed at any time. Under it, an invariant (no task is queued without being in a queue or on its way; a task the worker-only flag marks is in the run queue; no unseen wake-up is uncovered; injected work is announced; a sleeping worker is woken) holds in every reachable state. | None: any number of tasks, waking threads, queued entries and steps (unbounded executions, infinite time) | 3 s |
| `verify/h2_frame.rs` | **Gióng's HTTP/2 frame code reads and writes exactly the formats Vest proves.** `Head::parse` returns the frame header that Vest's parser for `verify/h2_frame.vest` returns from the same bytes, less the reserved bit; `read_u32` and `dependency` read the fields Vest's SETTINGS, PRIORITY, RST_STREAM, GOAWAY and WINDOW_UPDATE formats have at those offsets; `write_head`, `write_settings`, `write_settings_ack`, `write_ping`, `write_goaway`, `write_rst` and `write_window_update` append exactly the bytes Vest serializes; `unpad` accepts exactly the payloads whose padding fits, and `unpadded` returns the payload without it. Hence: a header Gióng writes reads back as the same header, and two headers Gióng reads as the same differ at most in the reserved bit. Nothing in this code panics or reads past a slice given its `requires` (the handlers' length checks). | None: every input, every length | 4 s (vest_lib: about 2 min, once per version) |
| `verify/ipc_ring.rs` | For every capacity from 4 KiB to 1 GiB, any sequence of calls and **any value the peer process writes** into the shared memory (both positions and every record head): `push`, `has_room`, `peek`, `release` and `has_data` never read or write outside the direction's data area; never panic (no arithmetic overflow or underflow, no division by zero, the `debug_assert!` in `push` holds); `peek`'s loop ends; the record `peek` returns lies inside the data area, before the producer's checked tail, and is aligned; each side's position only grows, stays 8-byte aligned and at most one ring apart from the other side's checked position; a producer never moves past the consumer's checked head plus the capacity. | None: all capacities, all sequence lengths (the invariant is inductive), all peer behaviour | 2 s |

The untrusted peer is modelled exactly as it is: vstd specifies the standard atomics with
no knowledge of what a load returns, so every `head` and `tail` the ring loads is an
arbitrary `u64`, and every record head it reads is an arbitrary `u32`. Nothing in the proof
assumes the peer follows the protocol.

**What it found.** A wrap marker (a record head of `u32::MAX`) at offset 0 was followed
like any other: the consumer skipped a whole ring and looked again. No producer writes one
there (every record fits from offset 0), but a peer that did, and kept moving `tail` one
ring ahead, could keep `peek` looping, and with it the worker, for as long as it kept
winning the race. Verus could not prove that the loop ends; `peek` now reports the marker
as corrupt (`GIONG-E0091`), and the loop runs at most twice. The test
`a_wrap_marker_at_the_start_of_the_data_area_is_reported` covers it.

**Planted bugs.** `scripts/verus.py planted` puts each of these into a copy of the proof and
fails unless Verus rejects it, so a proof that has become vacuous (proving anything) is
caught by CI:

- `run_batch` polling a task without `RunFlag::begin_poll` (the flag stays set, so every
  later wake-up skips the queue);
- `begin_poll` clearing the shared flag but not the worker-only one (a later wake-up on the
  worker's thread skips the queue);
- `Doorbell::take` finding `pending` set, swapping it off, and leaving the injector's
  contents where they are;
- `prepare_park` not looking at `pending` after announcing the sleep;
- `Doorbell::ring` taking the `sleeping` flag but writing no eventfd;
- the worker sleeping with tasks still in its run queue;
- `checked_head` accepting a head more than one ring behind the tail (the producer's room
  underflows);
- `peek` following a wrap marker at offset 0 (the loop does not end);
- `peek` returning a record that runs past the end of the data area;
- `push` forgetting the room a wrap marker skips (it would pass the consumer's head).

## A worker never forgets a task

`verify/wakeups.rs` is a model, not the code: one step per atomic operation of the code,
under sequential consistency. The C++ memory model's weaker outcomes for the same
handshakes are loom's job (`scripts/check.sh loom`, `src/notify.rs`), for two or three
threads; Verus covers what loom cannot, any number of tasks, threads and steps, forever.

The worker's steps follow `Worker::drive` and `run_batch`: `drain_injected` (`take`: a load
of `pending`, and only when it is set a swap, then the injector's contents onto the run
queue: the injector carries a task's slot, and `Worker::enqueue` finds its block through
the task table, or drops the wake-up if the task has ended), the batch (its budget is the
queue's length; each entry popped is skipped if its
task is gone, else `start_poll`, which clears both halves of the run flag, and a poll that
reads the task's state and may finish it), then either another turn (tasks are runnable, or the
spin loop, a probe or a timer found work) or `prepare_park` (swap `sleeping`, read
`pending`; a waiting balanced job also stops the sleep) and a sleep until the eventfd is
written, and `unpark`. Where the code's path depends on something the model leaves out
(a poll's result, what the spin loop sees, balanced jobs), the model lets either path
happen. A wake-up on the worker's own thread (`waker_wake_by_ref` there) publishes and then
`try_enqueue_here`s: with neither flag set, a plain store of the worker-only `local` and a
push onto the run queue; it never writes the shared flag, whose release sequence a plain
store would break on Arm (loom's `run_flag_here_two_wakers_unshared` found that lost
wake-up), so a task woken from both sides may be queued twice. A waking thread's steps
follow `wake_by_ref` and `inject`: publish the task's new state, `try_enqueue` (a swap),
push into the injector, `ring` (swap `pending`, load
`sleeping`, swap it to elect one writer), write the eventfd.

The property is liveness, so it needs an assumption about scheduling: **weak fairness**,
the worker and each waking thread, when able to take a step, eventually take it. Nothing
else: other threads may start wake-ups or not, the worker's own wake-ups and spawns and the
kernel's spurious returns may come at any time and as often as they like. The proof
follows the classic WF1 rule from a wake-up to the poll: a waker that published calls
`try_enqueue`; a task that won it is pushed into the injector; the waker that pushed rings
the doorbell; a worker asleep after the ring is woken because one waker saw `sleeping` and
writes the eventfd; the worker comes round to `drain_injected`; and a task in the run queue
gets nearer the front with each pop (entries are only ever added behind it) until its poll
reads the new state. A replay (feature `unstable-record`) is outside the model: `drive`
hands the worker to `drive_replay`, which polls the tasks a recording names in its order,
so the wake-ups that mattered are the recorded ones; the recording hooks in `run_batch`
and `drain_injected` touch only the worker's own thread-locals. So does what else the
injector carries besides wake-ups (a closure to run, a shutdown, a wake-up that a socket's
wait list gave from another thread and the worker is to look after, `Worker::wake_owed`):
none of it touches the doorbell, a run flag or the run queue. The prefetch hints in `run_batch`
(a worker with many tasks starts loading the tasks a few places ahead in the queue) read
the queue and change nothing. The run queue's entries are pointers to the tasks' blocks,
each with a count of its block in the block's head (plain, the worker's own: no other
thread reads it); the model's entries are the tasks themselves, and the count is memory
management, checked by Miri and by loom's `taskbox::models`, not part of the handshake.
With `Builder::short_polls_first`, a
batch moves an entry whose task's recent polls were long from the run queue to a list of
its own instead of polling it, without `begin_poll` (its flag stays set, so a wake-up
meanwhile adds no second entry); the same turn polls that list, one task at a time with a
non-blocking exchange of I/O and a batch of the newly runnable tasks between them, and
puts back on the run queue any entry left in it, so no entry is lost or passed over
before the turn ends. With `Builder::lifo_slot`, a turn runs `run_lifo`, a copy of
`run_batch` (the same `poll_entry!`, so the same `start_poll` before each poll): after a
poll that added exactly one entry to the run queue besides the polled task's own, it may
take that entry, from the back, and poll it at once, at most three times per entry popped
from the front (and not while a fan-out, a poll that added more, still has entries ahead
in the queue: then it only waits, which takes nothing out of order). Entries are only ever
taken from behind the ones that were waiting, each one taken is polled right away, and the
front still moves by one entry per step of the budget, so a task in the queue still gets
nearer the front with each pop; an entry past the three stays where it was, at the back.
The default turn (`run_batch` inlined in `drive`) does not change. Tasks left for the end of
a batch (`spawn_at_turn_end`, `yield_to_turn_end`, for giong-http's WebSocket writer) are
outside the model too: only the worker's own spawns and wake-ups are left there, never a
wake-up from another thread; they wait in a list of their own, not in the run queue, so no
entry of the run queue is ever passed; and `drive` polls them all (`end_turn`, a batch of
exactly that list) before the turn can end in `prepare_park`. The look at the driver that a
worker counting its rests takes between `prepare_park` and the sleep (`note_rest`, for
giong-http's overload control) changes nothing the model tracks: it does not wait, and what
it finds, the eventfd's wake-up included, stays for the park that follows, which then
returns at once. `assumptions_are_satisfiable` builds an execution that meets every
assumption with a task waiting, so the theorem is not vacuously true.

The code it models is pinned: `verify/pins.txt` holds a hash of the tokens of each
function the model describes (`RunFlag`, `Doorbell`, `waker_wake_by_ref`, `start_poll`,
`TaskWaker`'s `wake_by_ref` and `start_poll` for the main future, `run_batch` and the
`poll_entry!` macro that holds its poll, `inject`,
`drive`, `drain_injected` and the `Worker::enqueue` it calls for each wake-up). A change to any of them fails the `lint`
job's drift check until someone has checked the model against it and updated the line
(`scripts/verus.py pins` prints the new ones). That is a prompt for review, not a proof
that model and code agree.

Proof size: the model is 202 lines for about 223 lines of pinned code (much of `drive` and
`run_batch` is timers, profiling and I/O the model leaves out); the invariant, the fairness
rules, the liveness chain and the witness are 1,370 lines: about 6 lines of proof per line
of code, between Atmosphere (about 3:1) and Lion's liveness proof of a runtime (about
12:1).

## HTTP/2 frames: Gióng's code against Vest's proven formats

[Vest](https://github.com/secure-foundations/vest) (Cai et al., USENIX Security 2025)
compiles an RFC-like description of a binary format into Rust parsers and serializers
built from combinators (`vest_lib`) that carry Verus proofs: serializing then parsing gives
the value back, parsing then serializing gives the bytes back, and two byte strings never
parse to the same value (no malleability, so nothing can be smuggled past a parser in a
second encoding). `verify/h2_frame.vest` describes the HTTP/2 frame layer (RFC 9113,
sections 4.1 and 6): the 9-byte header, a SETTINGS entry, and the PRIORITY, RST_STREAM,
PING, GOAWAY and WINDOW_UPDATE payloads. `vest` 0.2.4 generates `verify/h2_frame_vest.rs`
from it (2,431 lines from 54; never edited by hand: `scripts/verus.py prove` regenerates it
and fails on any difference), and Verus checks it against the pinned `vest_lib`.

**Why Gióng ships its own code, proven equal, rather than Vest's.** The pilot measured the
code Vest generates against `giong-http/src/h2/frame.rs`, both compiled as Gióng's release
profile builds them (`bench/vest-frames.sh`, raw data in `bench/results/vest-frames/`):

| Per item, best of 30 x 50 x 4,096 | Gióng | Vest | Vest against Gióng |
| --- | --- | --- | --- |
| Frame header, parse | 1.11 ns | 1.11 ns | +0% |
| Frame header, write into a `Vec` | 1.67 ns | 2.43 ns | +46% |
| SETTINGS entry, parse | 0.35 ns | 0.35 ns | +0% |
| WINDOW_UPDATE / GOAWAY / PRIORITY payload, parse | 0.48 / 0.60 / 0.52 ns | 0.32 / 0.28 / 0.26 ns | -34% to -54% |

The payload readers' difference is the benchmark's loops (LLVM unrolls Vest's twice as far),
not the parsers, and a fraction of a nanosecond on frames that come rarely; the serializer is
46% slower (it writes byte by byte), and every frame Gióng sends has a header. Built with thin
LTO instead, Vest's header parser does not inline and takes 2.4 to 4.4 ns. And `vest_lib`
does not build on Rust 1.80 (it calls `str::from_utf8`, stable since 1.87), and would add
`vstd`, three Verus proc-macro crates and `verus_syn` to every build of `giong-http`, each
pinned to an exact nightly-dated version. So the code that ships stays Gióng's, unchanged
(0 instructions of difference), and `verify/h2_frame.rs` proves it computes what Vest's
proven formats compute: the guarantees of Vest's theorems, without its code.

**What it found.** Nothing wrong in Gióng's frame code. In Vest 0.2.4: a format with a
`bits { }` field (the natural way to write "1 reserved bit, 31-bit stream identifier")
generates a `lemma_static_len_matches_byte_len` that Verus rejects (the nested format's
`byte_len` is never revealed); the spec here uses plain `u32` fields and states the reserved
bit in the proof instead. A parametric format (the padded DATA payload, whose length
depends on the frame's) gets no executable constructor, and the DSL has no NUL-terminated
string, which rules out Postgres messages today.

**Proof size.** 164 lines of code in the mirrored parts of `frame.rs`; 114 lines of
annotations inside the mirror and 230 lines of specification, lemmas and theorems around
it: 2.1 lines of proof per line of code, besides what Vest generates.

## Proof size of the ring

213 lines of code in `src/ipc/ring.rs` (without its tests), 248 lines of specification,
proof and trusted model in `verify/ipc_ring.rs`: 1.2 lines of proof per line of code. A
ring of integer positions is at the easy end.

## How the code and the proof stay one

`verify/ipc_ring.rs` holds, between `// verus-mirror: begin` and `// verus-mirror: end`, the
whole of `src/ipc/ring.rs` except its tests, with Verus annotations added: `requires` and
`ensures` on functions, `invariant` and `decreases` on loops, `proof { }` blocks, named
return values (`-> (r: T)`), and `#[verifier::...]` attributes. `scripts/verus.py drift`
removes exactly those, drops comments and the tests module, and compares the two token by
token. Visibility is not compared (Verus wants `pub` on a const the source declares
`pub(crate)`). Any other difference fails the `lint` job with the first tokens that differ.

`verify/h2_frame.rs` mirrors only parts of `giong-http/src/h2/frame.rs`: the source has
`verus-mirror` markers of its own (the constants and `Reason`; `Head` to
`write_window_update`), and the drift check compares what is between each pair, in order.
`write_headers` (it cuts a block with `chunks` and `peekable`, which vstd does not specify)
and the tests are outside.

So a change to `src/ipc/ring.rs` (or to a mirrored part of `frame.rs`) is made twice: in the source, and the same edit in the
mirror. Then `scripts/verus.py all` says whether the proof still holds; if it does not,
either the change broke a property (fix the change) or the proof needs another step (add
it in a `proof { }` block, or a lemma above the mirror).

Rules the drift check enforces:

- The executable code inside the mirror is the source's: proof code goes in `proof { }`
  blocks (an `assert` outside one is refused), on lines of its own, and spec clauses each
  start with the keyword alone on its line, ending at the line that opens the body (the
  layout `verusfmt` produces).
- A `for` loop may name its ghost iterator (`for x in it: e`), for its invariant; the
  name is removed.
- Nothing may be trusted without a reason: an `#[verifier::external_body]` or
  `#[verifier::external]` item, and the function of each `assume_specification`, must be
  listed in `TRUSTED` in `scripts/verus.py`, with why, and `assume(` and `admit(` are
  refused anywhere.

## What is trusted

What Verus takes on faith, in `verify/ipc_ring.rs`'s `mem` module and in `TRUSTED`:

- **Raw memory.** `writable(p, n)` says `n` bytes from `p` lie in one allocation this
  process may use. Two axioms: a block's front part, and the `m` bytes `k` into it, are
  writable too. `pointer::add` requires the block it moves within; `copy_nonoverlapping`
  requires a readable source and a writable destination; `<[T]>::as_ptr` and
  `as_mut_ptr` give their slice's length. The source and destination of each copy never
  overlap (a local array or the caller's message, and the mapping); that is not proven.
- **`Ring::new`**: the constructor casts the mapping's base and takes the address of a
  `Dir`; its `ensures` restates its `# Safety` contract (a mapping of the right length, a
  capacity in range).
- **`Ring::dir`**: dereferences the shared `Dir`. Only its atomics are read through it.
- **Byte order** (`verify/h2_frame.rs`): `u32::from_be_bytes`, `u32::to_be_bytes` and
  `u16::to_be_bytes` are big-endian, as the standard library documents (vstd does not
  specify them). `MAX_FRAME_SIZE_LIMIT` and `MAX_WINDOW` are `(1 << 24) - 1` and
  `(1 << 31) - 1`, which Verus cannot evaluate outside its bit-vector mode; rustc checks
  them.
- **Vest**: its compiler is not verified (Verus checks what it generates), and `vest_lib`
  is verified by the pinned Verus in CI.
- **The wake-up model** (`verify/wakeups.rs`) is trusted to describe the pinned code; see
  above.
- **Verus, Z3 and rustc** themselves.

## What is not covered

- **Weak memory orderings** in the wake-up handshakes: loom checks those, for small
  bounds. Verus assumes each atomic operation takes effect at once, in one order.
- **What the wake-up model leaves out**: that a balanced job itself is taken (`JobCount`,
  `spawn_balanced`; only its effect on the sleep is modelled), `Inject::Run`, `Shutdown`
  and `Poke`, a closed injector, the reuse of slots (a wake-up from another thread that
  reaches the worker after its task ended wakes the task that took the slot since: an
  extra poll, harmless), and polls that never return (a
  task that blocks its worker is outside any runtime's promise). Completions the driver
  handles on the way out of a sleep wake tasks before `unpark`; the model has them just
  after it, which is the same (they touch neither `pending` nor `sleeping`).
- **The callers in `src/ipc.rs`.** That `release` gets the length `peek` returned, that a
  message is at most `max_message` long (checked there before `push`), and the sleeping
  handshakes, are not proven. Each is a precondition the proof states (`release`'s
  `requires`, `push`'s `requires`).
- **The producer's writes are not tracked one by one.** The proof shows the producer's
  position never passes the consumer's checked head plus the capacity, and that each write
  lies inside the data area; that each write lies between the old and the new position is
  plain from the code, not proven.
- **Concurrency and memory ordering.** Every load is arbitrary, so no interleaving of the
  peer's writes can break what is proven. Whether an honest peer's records arrive intact
  (ordering of the data writes against the `tail` store) is the job of the tests and of
  TSan.
- **Fewer than 2^64 - 2^30 bytes sent.** The producer's position is a `u64`; `push`
  requires that it has room to grow (centuries at memory speed). The consumer's position is
  bounded by the tail it checked, so no peer can make it overflow.

- **The HTTP/2 frame handlers.** `server.rs` and `client/h2.rs` check each payload's length,
  then read its fields with `read_u32` at fixed offsets. `lemma_payload_fields` proves that
  at those offsets Vest's formats have those fields; that each handler uses the right
  offset, and checks the length first, is not proven (a handler that did not would panic in
  `read_u32`, which the tests and fuzz targets would find). `write_headers`, HPACK, flow
  control and the stream state machine are outside the proof.

## Verus version

`VERUS_VERSION` in `scripts/verus.py` pins the release (0.2026.11.22.1ce6a59), and
`VERUS_SHA256` the sha256 of its archive: `install` refuses an archive with another hash,
or one with a file outside `verus-x86-linux/`, so a replaced release asset never runs in
CI or on a developer's machine. Each Verus release is built against one Rust toolchain
(`VERUS_TOOLCHAIN`, 1.100.0, CI's `RUST_STABLE`). To move to a newer Verus: change all
three (the new archive's sha256 from a download you have checked), run `scripts/verus.py install` and
`all`, and fix what the new version rejects (its syntax still moves: this release wants
`final(self)` for the value of `&mut self` in an `ensures`).

`VEST_VERSION` pins Vest (0.2.4): `vest_lib`, checked against `VEST_LIB_SHA256` and
built against the vstd of the pinned Verus (both dated 2026-11-22), and the `vest`
compiler (`cargo install --locked`, so cargo checks it against the crates.io index).
`install` puts both in `target/verus/vest`; `prove` verifies `vest_lib` once per version
(about 2 minutes on 4 cores; CI keeps it in its cache) and exports it for the proofs that
import it. A newer Verus needs the `vest_lib` built for its vstd, so the two move
together.
