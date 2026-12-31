# Commands, CI jobs and test settings

Run these from the repository root. All tests use loopback; none needs the internet.

```bash
scripts/preflight.sh          # the gate before every push: every check CI runs that the changed files call for
scripts/preflight.sh --quick  # the fast part, while iterating
scripts/preflight.sh --against 172,173   # also merge with those open pull requests
scripts/preflight.sh --install           # the toolchains and tools the gate needs (CI's pinned stable, 1.80, 1.85, nightly, cargo-fuzz, semver-checks)

cargo build --workspace --all-features
cargo test --workspace --all-features            # everything, debug build
cargo test -p giong-http --all-features          # its HTTPS and client tests need the features
cargo check --workspace --all-features --target x86_64-pc-windows-msvc   # Windows (rustup target add it first)

cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
scripts/msrv.sh                     # the minimum Rust versions (1.80, 1.85 for giong-quic), libraries only; CI runs the same

scripts/check.sh test        # release build, every test 5 times (doctests once); ROUNDS=1 for one pass
TEST_JOBS=4 scripts/check.sh test   # the same, four test binaries at once, as in the merge queue
scripts/check.sh fallback    # the same on the ring setups of kernels older than 6.1, then on epoll
scripts/check.sh epoll       # the tests on the epoll driver only
scripts/check.sh seccomp     # io_uring blocked as in Docker (scripts/no-io-uring.py): giong picks epoll
scripts/check.sh tsan        # ThreadSanitizer (nightly + rust-src)
scripts/check.sh loom        # loom models of the cross-thread wake-ups (src/notify.rs) and of the oneshot channel
scripts/check.sh kani        # Kani proofs of the unsafe core (docs/kani.md; needs kani-verifier 0.68.0)
scripts/check.sh verus       # Verus proofs in verify/ (docs/verus.md; `python3 scripts/verus.py install` first)
scripts/check.sh soak        # minutes of connection churn, plain, over TLS and over HTTP/3, then checks for leaks
scripts/kernels.sh           # the suite on real 5.15 (epoll), 6.0 and 6.1 kernels in QEMU (slow)
KTLS=1 scripts/kernels.sh 5.15.225 6.1.155 6.18.63   # with the kernel's tls module loaded (kernel TLS)
scripts/valgrind.sh          # memcheck on the single-threaded suites
python3 scripts/release.py check   # READMEs, CHANGELOG and site agree with the version
giong-proto/conformance/run.sh     # Google's protobuf conformance suite (builds the runner once, ~10 min)
(cd giong-proto/conformance && cargo test --release)   # differential tests against prost
giong-grpc/interop/run.sh          # gRPC's interoperability cases against grpc-go, both directions (needs Go 1.24+)
scripts/semver.sh            # no breaking API change since the last release (cargo-semver-checks)
SINCE=v1.7.0 scripts/companions.sh   # the companion crates of that release build with this giong (CI's `semver` runs it with the first release that has giong's `grants`)
scripts/instr.py check       # instructions per operation and heap per idle connection vs bench/instr/baseline.csv
```

## What the CI jobs check

What runs when is in [WORKFLOW.md](../WORKFLOW.md#ci-tiers). In the merge queue
CI runs, beside lint, MSRV and the tests, `semver` (`scripts/semver.sh`: `cargo-semver-checks` against the last
release, so no breaking change lands between releases; what the 1.x promise covers, which
features the check looks at, and the rules for growing the API without breaking it, are in
`docs/STABILITY.md`), `instr` (`scripts/instr.py`:
instructions per operation on the hot paths, counted by callgrind, and heap per idle
connection, both within 1% of `bench/instr/baseline.csv`; a change meant to move them
commits the new baseline the job prints, see `bench/instr/README.md`), `kani` (the proofs
in `docs/kani.md`; a change to the slab, the buffer pool, `KernelBox` or the io_uring
operation lifecycle keeps them passing), `verus` (the proofs in `docs/verus.md`: a change
to `src/ipc/ring.rs` is made in its mirror in `verify/ipc_ring.rs` too, and a change between
the `verus-mirror` markers of `giong-http/src/h2/frame.rs` in `verify/h2_frame.rs`, or `lint`'s
drift check fails; a change to a function `verify/pins.txt` lists is checked against the model
in `verify/wakeups.rs`, then its pin updated), `miri`, `loom`, the `kernels` jobs, the tests inside Docker's default seccomp
profile (`docker`), HTTP/2 conformance with h2spec (`h2spec`), HTTP/3 and QUIC with h3spec
(`h3spec`), HTTP/3 against Chrome and aioquic each way (`h3-interop`,
`scripts/h3-interop.sh`), `giong-gateway epp` behind a real Envoy and against a real
Kubernetes API (`epp-envoy`, `scripts/epp-envoy.sh` and `scripts/epp-kube.sh`) and the database crates against other server versions (`servers`),
every crate's tests on macOS 15 and 26 (`macos.yml`) and on Windows Server 2022
and 2025 (`windows-runtime.yml`), and, every night, fuzzes the parsers
(`giong`, `giong-http`, `giong-tls`, `giong-postgres`, `giong-mysql`, `giong-redis`,
`giong-web`, `giong-mcp`, each in its `fuzz/`) and runs the soak test, on the
runner's kernel and on Linux 6.18 in QEMU; the 6.12 and 6.18 `kernels` jobs soak for a
minute in every queue run.

## Settings of a test run

`GIONG_RING_TIER=coop` or `GIONG_RING_TIER=basic` forces an older ring setup in any test
run, `GIONG_IO_URING_OFF=all` (or a list of names such as `packed-buffers`) turns off the
optional io_uring features that newer kernels have (`giong::IoUringFeature`), and
`GIONG_DRIVER=epoll` picks the epoll driver; `scripts/check.sh fallback` does all three for
you. `GIONG_RECV_MODE=single` (or `multishot`) fixes how io_uring arms stream receives, which
otherwise follows the worker's load: multishot while it keeps up, single-shot while it is
saturated (`Uring::recv_once`); the `coop` fallback tier runs with `single`. `GIONG_LIFO_SLOT=1` turns on `Builder::lifo_slot` in every runtime whose builder did not set it (the `lifo` fallback tier): a test that checks the order tasks run in without the slot sets `.lifo_slot(false)`. `GIONG_SANDBOX=read-write` runs every runtime of a test run in a best-effort sandbox
(`giong::sandbox`): a new io_uring operation or SQE flag the driver submits needs its rule in
`src/sandbox/linux.rs` (`every_operation_giong_submits_has_a_sandbox_rule` checks the opcodes),
or the suite fails under it with `EACCES`. `GIONG_ZERO_COPY_MIN=<bytes>` moves the size from which TCP sends from bytes that cannot
change (`&'static [u8]`, `Rc<[u8]>`, `Arc<[u8]>`) go out without a copy (16 KiB), for
benchmarks.

The kernel TLS tests in `giong-tls` skip themselves when the kernel has no `tls` module
(`sudo modprobe tls` loads it; containers need it loaded on the host).
`GIONG_KTLS_REQUIRED=1` turns those skips into failures; CI sets it wherever the module
is loaded.
