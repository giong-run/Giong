# Traps

What cost time before, by the area it is in. Read the section of the area you change; the
rest can wait. A new trap goes here, in the pull request that found it, when it would cost
the next one an hour and neither the compiler nor a test says it. One that a check can
catch becomes a check instead, and an entry a check has made pointless is deleted.

## The network and the drivers

- **TCP keeps no message boundaries.** On Linux 6.12 and newer, streams receive through
  packed buffer rings, and a receive ends wherever a shared buffer fills up: a test that
  takes one `recv()` for one message passes on older kernels and fails there. Read by
  length (`recv_exact` in the tests) or by a delimiter.
- **`MSG_DONTWAIT` on a macOS send does not mean "do not wait for room".** Only the
  socket's non-blocking mode does that. The flag only makes a send give up at once with
  `EAGAIN` when another thread holds the socket's send-buffer lock, and kqueue never reports
  the lock coming free. The workers' UDP sockets of a port are one socket on macOS, so a
  send there passes `sys::SEND_DONTWAIT` (0 on macOS), never `MSG_DONTWAIT`, and a UDP
  `EAGAIN` is retried on a timer (`driver/readiness/nobufs.rs`), not waited out on a
  "writable" event, which a UDP socket with room never sends again.
- **gVisor is not Linux.** Its network stack records `SO_REUSEPORT` when a socket binds
  (Linux reads it when the next socket binds), its `somaxconn` is 1024, and it has no
  `SO_COOKIE` and no io_uring giong can use. Socket code that relies on when Linux reads
  an option needs a run of `scripts/gvisor.sh` (CI's `gvisor` job).
- **Deadlines reach only some operations.** Inside a `giong::task::Scope` with a deadline,
  the io_uring driver links the deadline (`IORING_OP_LINK_TIMEOUT`) to the operations that
  wait on a peer (`Io::links_deadline`: connect, one-off reads, waiting for a writable or
  readable descriptor). Multishot receive and accept cannot carry a linked timeout, and sends
  and file I/O are left out on purpose (about 0.3 µs each, `bench/deadline.sh`); the scope's
  timer ends those. Keep this split when adding an `Io` variant.
- **Children of a `Scope` cannot borrow the scope.** They are stored inside it. Tests and
  examples give a child `scope.cancel_handle()` or open a `Scope` inside the child.

## giong's own cryptography and the key process

Files: `src/pq/` of giong-tls and of giong-quic, `giong-tls/src/key_process.rs`.

- **LLVM turns a mask it can prove is 0 or all ones into a branch.** In `src/pq`'s P-384
  (`p384_secret.rs`), a mask made from a secret goes through `p384::barrier` before it
  selects, or the table lookups compile to `jne` on the key (scripts/ct.sh caught it).
  memcheck reports branches and addresses, not conditional moves: a `cmov` on a secret
  passes the gate, and is fine, since it takes the same time either way. aarch64 differs:
  LLVM made the reductions' final select `tbnz` over moves there (the queue-only
  `arm64 (constant-time)` job caught it), so `reduce` and `sub` pass their mask through
  `select_mask`, a barrier on aarch64 only. Check new select code on both architectures.
- **A `#[target_feature]` copy only recompiles what is inlined into it.** In `src/pq`
  of giong-tls (and its copy in giong-quic), a function compiled again for AVX-512VL
  that calls the AVX2 function gets the AVX2 code unchanged: put the body in an
  `#[inline(always)]` helper and call that from both. valgrind has no AVX-512, so
  callgrind counts of `src/pq` are of the AVX2 code; time the AVX-512 path, and compare
  every SIMD kernel bit for bit with the plain one (the `wide_*` tests).
- **`src/pq/p384_field.rs` is generated.** The P-384 field products of giong-tls (and
  its copy in giong-quic) are straight-line code and inline assembly written by
  `scripts/gen-p384.py`, which rewrites both copies: edit the script, never the file. The
  compiler does not unroll the 6-limb loops itself, and the unrolled code is twice as fast.
- **giong-tls's key process runs before `main`, sealed.** `Certificates::from_pem_isolated`
  re-executes `/proc/self/exe`; a `.init_array` function in `giong-tls/src/key_process.rs`
  serves as the key process when `GIONG_TLS_KEY_PROCESS` is set and stdin is a
  `SOCK_SEQPACKET` socket. Before `main`, std has not ignored `SIGPIPE`: send with
  `MSG_NOSIGNAL`. After the seal, any system call missing from its seccomp list kills the
  process (`dmesg` shows `audit: type=1326 ... syscall=N`): std's debug builds call
  `fcntl(F_GETFD)` before closing a descriptor, and aws-lc-rs calls `fstat` on a thread's
  first signature (hence the warm-up signature in every thread before the seal). Run
  `tests/key_process.rs` with and without `--all-features` after touching it.

## ThreadSanitizer, valgrind, Verus and tests with processes

- **A Verus proof that stops verifying after a harmless-looking edit.** Verus's syntax
  still moves between releases (the pinned one wants `final(self)` for the new value of
  `&mut self` in an `ensures`); a `broadcast use` of axioms at module level must name them
  from another module (`mem::` in `verify/ipc_ring.rs`), or Verus reports a cycle; and a
  quantifier Verus cannot find a trigger for needs `#[trigger]`. `scripts/verus.py planted`
  failing with "MISSED" means the proof accepts a bug it used to reject: the proof has
  become vacuous somewhere, which is worse than a failure (docs/verus.md).
- **Several worktrees, one target directory.** ThreadSanitizer builds share
  `$CARGO_TARGET_DIR/tsan`; two worktrees using the same one give stale, misleading
  results. Give each worktree its own `CARGO_TARGET_DIR`.
- **valgrind and threads.** valgrind treats `io_uring_enter` as non-blocking, so a test
  with a second thread waiting in it stalls. `scripts/valgrind.sh` lists the suites and
  tests it leaves out for this reason; a timeout there is not a bug in giong.
- **`SIGTERM` under ThreadSanitizer.** `sigterm_triggers_a_graceful_shutdown` is skipped
  under TSan on purpose (see the comment in `scripts/check.sh`).
- **A fresh target directory** takes a few minutes for `scripts/check.sh tsan`, because it
  rebuilds the standard library.
- **Signals are process-wide.** A test that installs a handler (`giong::signal::listen`)
  changes the whole test binary, so such tests live in `tests/signal.rs`. Tests that need
  a child process with a particular environment re-run their own test binary with an
  environment variable set (see `tests/process.rs` and `tests/activation.rs`).

## Code that runs on giong

- **Crates from the Tokio ecosystem.** Prefer the giong crate for the job
  ([Choosing crates](../../README.md#choosing-crates)). A crate that takes a stream and is driven by your task (h2, tokio-rustls,
  tokio-tungstenite, hyper's `conn`, tokio-util's codecs) runs over
  `giong_compat::Compat`; flush after writing, as with `BufWriter`. One that needs Tokio's
  reactor, timers or `tokio::spawn` panics with "there is no reactor running": `Compat`
  cannot fix that (see `giong-compat/README.md`).
- **Blocking or CPU-heavy code in a task.** A task that blocks or computes for more than
  about 100 µs holds up every connection on its worker. Put it in `giong::spawn_blocking`
  (waiting) or `giong::spawn_compute` (computing), never `std::thread::spawn` per call.
  Closures there run on plain threads: giong's I/O and timers panic in them (`GIONG-E0011`).
  `Builder::hang_guard(Duration::from_millis(100))` reports a worker held that way on
  stderr (`GIONG-E0027`, one JSON line with the task, its CPU time and the system call it
  waits in) and in `Handle::hangs()`; giong-mcp's `overview` lists them.
- **A future kept but not polled.** A `giong::sync` lock (or a bounded channel's free slot)
  goes to the first waiter in line, also when its task has stopped polling it: the `&mut`
  arm of a `select!` whose other arm awaits the same lock hangs the task for good. Drop such
  a future or spawn it before awaiting anything else. `Builder::wait_guard(Duration::from_secs(5))`
  reports it and other stuck locks (`GIONG-E0029`) on stderr, in `Handle::stuck_waits()` and
  in giong-mcp's `overview`.
- **One tenant starving the others.** A server shared by tenants gives each a
  `giong::budget::Budget` and runs its requests in it (`budget.spawn`, `budget.enter`, or
  `budget.reserve` and `budget.spawn_compute` in the handler). The waiting forms are the
  default; `try_` forms refuse with `GIONG-E0080`, which a server answers with 503.

## CI and pull requests in flight

- **Pull requests in flight conflict in the merge queue.** One that merges first can put
  another out of date while the queue is testing it, and the queue ejects it. Before
  enqueueing, `scripts/preflight.sh --against <open pull requests>` names the files that
  conflict; the usual ones are README test counts and shared platform files. Two pull
  requests can also each pass alone and fail together: `bench/instr/baseline.csv` limits
  are the usual case (both add a little heap to the same path). Merge `main` in and run
  `scripts/instr.py check` again when the other one lands first.
- **A CI step named `net: ` is rerun by the CI gate when it fails** (docs/DEVELOPMENT.md,
  "When CI fails outside the code"). Only downloads and installs go there, through
  `scripts/ci-net.sh` or `.github/actions/apt-install`; a bare `apt-get` or `curl` in a
  workflow goes to a mirror every run and fails the whole run when the mirror does.
